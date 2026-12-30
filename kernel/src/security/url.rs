//! Minimal URL parser for policy checks.
//!
//! It never fetches anything. It is deliberately strict: a URL whose authority
//! could be read two ways by two parsers is reported as malformed instead of
//! being interpreted.
use std::net::{Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlError {
    Empty,
    NoScheme,
    InvalidScheme,
    InvalidAuthority,
    InvalidHost,
    InvalidPort,
    ControlCharacter,
}

impl UrlError {
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::NoScheme => "no scheme",
            Self::InvalidScheme => "invalid scheme",
            Self::InvalidAuthority => "ambiguous authority",
            Self::InvalidHost => "invalid host",
            Self::InvalidPort => "invalid port",
            Self::ControlCharacter => "control character or space",
        }
    }
}

/// The parts of a URL the engine reasons about. Slices borrow from the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedUrl<'a> {
    pub scheme: &'a str,
    pub userinfo: Option<&'a str>,
    /// Host as written, without userinfo or port. IPv6 literals keep brackets.
    pub host: Option<&'a str>,
    pub port: Option<u16>,
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub fragment: Option<&'a str>,
    /// True when there is no `//` authority, as in `javascript:` or `data:`.
    pub opaque: bool,
}

/// Scheme, host and effective port. Two URLs are same-origin when these match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlOrigin {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

pub fn default_port(scheme: &str) -> Option<u16> {
    if scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("wss") {
        Some(443)
    } else if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("ws") {
        Some(80)
    } else if scheme.eq_ignore_ascii_case("ftp") {
        Some(21)
    } else {
        None
    }
}

pub fn parse_url(url: &str) -> Result<ParsedUrl<'_>, UrlError> {
    if url.is_empty() {
        return Err(UrlError::Empty);
    }
    if url.chars().any(|c| c.is_control() || c == ' ') {
        return Err(UrlError::ControlCharacter);
    }
    let colon = url.find(':').ok_or(UrlError::NoScheme)?;
    let scheme = &url[..colon];
    let valid_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !valid_scheme {
        return Err(UrlError::InvalidScheme);
    }
    let rest = &url[colon + 1..];
    let Some(after) = rest.strip_prefix("//") else {
        return Ok(ParsedUrl {
            scheme,
            userinfo: None,
            host: None,
            port: None,
            path: rest,
            query: None,
            fragment: None,
            opaque: true,
        });
    };
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let authority = &after[..end];
    let tail = &after[end..];
    if authority.contains('\\') {
        return Err(UrlError::InvalidAuthority);
    }
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(at) => (Some(&authority[..at]), &authority[at + 1..]),
        None => (None, authority),
    };
    let (host, port_text) = if let Some(inner) = hostport.strip_prefix('[') {
        let close = inner.find(']').ok_or(UrlError::InvalidHost)?;
        let after_bracket = &inner[close + 1..];
        let port = match after_bracket.strip_prefix(':') {
            Some(p) => Some(p),
            None if after_bracket.is_empty() => None,
            None => return Err(UrlError::InvalidAuthority),
        };
        (&hostport[..close + 2], port)
    } else {
        match hostport.rfind(':') {
            Some(i) => (&hostport[..i], Some(&hostport[i + 1..])),
            None => (hostport, None),
        }
    };
    let port = match port_text {
        None | Some("") => None,
        // Digits only: `+443` is not a port a browser would accept.
        Some(text) if text.bytes().all(|b| b.is_ascii_digit()) => {
            Some(text.parse::<u16>().map_err(|_| UrlError::InvalidPort)?)
        }
        Some(_) => return Err(UrlError::InvalidPort),
    };
    let bracketed = host.starts_with('[');
    let bare = if bracketed {
        &host[1..host.len() - 1]
    } else {
        host
    };
    let host_ok = if bracketed {
        bare.parse::<Ipv6Addr>().is_ok()
    } else {
        bare.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
    };
    if !host_ok {
        return Err(UrlError::InvalidHost);
    }
    let (path, query, fragment) = split_tail(tail);
    Ok(ParsedUrl {
        scheme,
        userinfo,
        host: Some(host),
        port,
        path,
        query,
        fragment,
        opaque: false,
    })
}

fn split_tail(tail: &str) -> (&str, Option<&str>, Option<&str>) {
    let (before_fragment, fragment) = match tail.find('#') {
        Some(i) => (&tail[..i], Some(&tail[i + 1..])),
        None => (tail, None),
    };
    let (path, query) = match before_fragment.find('?') {
        Some(i) => (&before_fragment[..i], Some(&before_fragment[i + 1..])),
        None => (before_fragment, None),
    };
    (path, query, fragment)
}

impl ParsedUrl<'_> {
    /// Lowercased host without the root label's trailing dot.
    pub fn normalized_host(&self) -> Option<String> {
        self.host.map(super::policy::normalize_host)
    }

    pub fn origin(&self) -> Option<UrlOrigin> {
        let host = self.normalized_host()?;
        let port = self.port.or_else(|| default_port(self.scheme)).unwrap_or(0);
        let scheme = self.scheme.to_ascii_lowercase();
        Some(UrlOrigin { scheme, host, port })
    }

    /// True when `self` and `other` share scheme, normalized host and effective
    /// port, or `None` when either URL has no host.
    pub fn same_origin(&self, other: &ParsedUrl<'_>) -> Option<bool> {
        let a_host = self.host?.trim_end_matches('.');
        let b_host = other.host?.trim_end_matches('.');
        let a_port = self.port.or_else(|| default_port(self.scheme)).unwrap_or(0);
        let b_port = other.port.or_else(|| default_port(other.scheme)).unwrap_or(0);
        Some(
            self.scheme.eq_ignore_ascii_case(other.scheme)
                && a_host.eq_ignore_ascii_case(b_host)
                && a_port == b_port,
        )
    }

    /// Write scheme and authority as written, for rebuilding a resolved URL.
    fn write_authority_prefix(&self, out: &mut String) -> Option<()> {
        use std::fmt::Write;
        let host = self.host?;
        out.push_str(self.scheme);
        out.push_str("://");
        out.push_str(host);
        if let Some(port) = self.port {
            let _ = write!(out, ":{port}");
        }
        Some(())
    }
}

/// True for anything a browser would resolve to an address without a name
/// lookup: dotted, decimal, octal or hex IPv4 forms, IPv6 literals and
/// bracketed addresses.
pub fn is_ip_literal(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return inner.parse::<Ipv6Addr>().is_ok() || inner.parse::<Ipv4Addr>().is_ok();
    }
    if host.parse::<Ipv4Addr>().is_ok() || host.parse::<Ipv6Addr>().is_ok() {
        return true;
    }
    let mut labels = 0;
    for label in host.split('.') {
        let numeric = match label.strip_prefix("0x").or_else(|| label.strip_prefix("0X")) {
            Some(hex) => !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()),
            None => !label.is_empty() && label.chars().all(|c| c.is_ascii_digit()),
        };
        if !numeric {
            return false;
        }
        labels += 1;
    }
    labels > 0
}

/// `localhost` and its subdomains resolve to the loopback interface.
pub fn is_loopback_name(host: &str) -> bool {
    let host = host.trim_end_matches('.').as_bytes();
    host.eq_ignore_ascii_case(b"localhost")
        || (host.len() > b".localhost".len()
            && host[host.len() - b".localhost".len()..].eq_ignore_ascii_case(b".localhost"))
}

/// Resolve `href` against `base`. Returns `None` when the reference cannot be
/// resolved without guessing.
pub fn resolve(base: &ParsedUrl<'_>, href: &str) -> Option<String> {
    if href.is_empty() || base.opaque {
        return None;
    }
    let host = base.host?;
    // An absolute reference, or one with a scheme of its own, stands alone.
    if parse_url(href).is_ok() {
        return Some(href.to_owned());
    }
    let prefix_cap = base.scheme.len() + 3 + host.len() + 6;
    if href.starts_with("//") {
        let mut out = String::with_capacity(base.scheme.len() + 1 + href.len());
        out.push_str(base.scheme);
        out.push(':');
        out.push_str(href);
        return Some(out);
    }
    if href.starts_with('/') {
        let mut out = String::with_capacity(prefix_cap + href.len());
        base.write_authority_prefix(&mut out)?;
        out.push_str(href);
        return Some(out);
    }
    if href.starts_with('#') {
        let extra = base.path.len() + base.query.map_or(0, |q| 1 + q.len()) + href.len();
        let mut out = String::with_capacity(prefix_cap + extra);
        base.write_authority_prefix(&mut out)?;
        out.push_str(base.path);
        if let Some(query) = base.query {
            out.push('?');
            out.push_str(query);
        }
        out.push_str(href);
        return Some(out);
    }
    if href.starts_with('?') {
        let mut out = String::with_capacity(prefix_cap + base.path.len() + href.len());
        base.write_authority_prefix(&mut out)?;
        out.push_str(base.path);
        out.push_str(href);
        return Some(out);
    }
    let directory = match base.path.rfind('/') {
        Some(i) => &base.path[..=i],
        None => "/",
    };
    let (path_part, suffix) = match href.find(['?', '#']) {
        Some(i) => (&href[..i], &href[i..]),
        None => (href, ""),
    };
    let mut segments: Vec<&str> = Vec::new();
    for segment in directory.split('/').chain(path_part.split('/')) {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let trailing = path_part.ends_with('/') || path_part.ends_with("/.") || path_part.ends_with("/..");
    let mut out = String::with_capacity(prefix_cap + 1 + directory.len() + href.len());
    base.write_authority_prefix(&mut out)?;
    out.push('/');
    for (idx, seg) in segments.iter().enumerate() {
        if idx > 0 {
            out.push('/');
        }
        out.push_str(seg);
    }
    if trailing && !out.ends_with('/') {
        out.push('/');
    }
    out.push_str(suffix);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_authority_forms() {
        let u = parse_url("https://user:pw@Example.COM:8443/a/b?x=1#f").unwrap();
        assert_eq!(u.scheme, "https");
        assert_eq!(u.userinfo, Some("user:pw"));
        assert_eq!(u.host, Some("Example.COM"));
        assert_eq!(u.port, Some(8443));
        assert_eq!(u.path, "/a/b");
        assert_eq!(u.query, Some("x=1"));
        assert_eq!(u.fragment, Some("f"));
        assert_eq!(
            u.origin(),
            Some(UrlOrigin {
                scheme: "https".into(),
                host: "example.com".into(),
                port: 8443
            })
        );
    }

    #[test]
    fn rejects_ambiguous_urls() {
        for bad in [
            "",
            "example.com/path",
            "https://exa\\mple.com/",
            "https://exa mple.com/",
            "https://ex%61mple.com/",
            "https://例え.jp/",
            "https://[::1/",
            "https://example.com:99999/",
        ] {
            assert!(parse_url(bad).is_err(), "{bad} should be malformed");
        }
        // An empty host parses; the policy layer rejects it for any scheme it allows.
        assert_eq!(parse_url("file:///C:/notes.txt").unwrap().host, Some(""));
    }

    #[test]
    fn numeric_hosts_are_ip_literals() {
        for host in [
            "127.0.0.1",
            "2130706433",
            "0x7f000001",
            "0177.0.0.1",
            "127.1",
            "[::1]",
            "[::ffff:127.0.0.1]",
        ] {
            assert!(is_ip_literal(host), "{host}");
        }
        for host in ["example.com", "1.example.com", "0x.example", "a1.2.3.4"] {
            assert!(!is_ip_literal(host), "{host}");
        }
    }

    #[test]
    fn resolves_relative_references() {
        let base = parse_url("https://example.com/a/b/c.html?q=1#f").unwrap();
        let cases = [
            ("/x", "https://example.com/x"),
            ("//other.test/x", "https://other.test/x"),
            ("d.html", "https://example.com/a/b/d.html"),
            ("../e.html", "https://example.com/a/e.html"),
            ("?z=2", "https://example.com/a/b/c.html?z=2"),
            ("#g", "https://example.com/a/b/c.html?q=1#g"),
            ("https://other.test/y", "https://other.test/y"),
        ];
        for (href, expected) in cases {
            assert_eq!(resolve(&base, href).as_deref(), Some(expected), "{href}");
        }
        assert_eq!(resolve(&base, ""), None);
    }

    #[test]
    fn loopback_and_default_ports_handle_case_and_unicode_safely() {
        assert!(is_loopback_name("LOCALHOST."));
        assert!(is_loopback_name("sub.LocalHost"));
        assert!(!is_loopback_name("notlocalhost"));
        assert!(!is_loopback_name("测试.localhost.example"));
        assert_eq!(default_port("HTTPS"), Some(443));
        assert_eq!(default_port("ws"), Some(80));
        assert_eq!(default_port("ftp"), Some(21));
        assert_eq!(default_port("file"), None);
    }
}
