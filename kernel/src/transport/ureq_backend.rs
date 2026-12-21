//! ureq implementation of the HTTP backend.
//!
//! One backend owns one `ureq::Agent`, so each lane has its own connection
//! pool and [`interrupt`](HttpBackend::interrupt) can only affect the request
//! running on that lane. A connection goes back to the pool only when its
//! response body was read to the end; a cancelled request therefore closes
//! its connection instead of returning it.
//!
//! Timeouts are phase budgets, see [`ProviderConfig`]: connect, response
//! headers, whole body, and optionally one read. `timeout_per_read` also
//! applies while waiting for the response headers.

use super::{
    ProviderConfig,
    http::{HttpBackend, HttpFailure, HttpRequest},
    sanitize,
};
use std::io::{self, Read};

const MAX_DETAIL_CHARS: usize = 200;
const ERROR_BODY_BYTES: u64 = 1024;

pub struct UreqBackend {
    agent: ureq::Agent,
}

impl UreqBackend {
    /// Builds an agent for the provider's endpoint policy. No I/O happens
    /// here: connections are opened by the first request.
    pub fn new(provider: &ProviderConfig) -> Self {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
        let mut builder = ureq::config::Config::builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_resolve(Some(provider.connect_timeout))
            .timeout_connect(Some(provider.connect_timeout))
            .timeout_recv_response(Some(provider.response_timeout))
            .timeout_recv_body(Some(provider.stream_timeout))
            .timeout_global(Some(
                provider.connect_timeout + provider.response_timeout + provider.stream_timeout,
            ))
            .max_idle_age(provider.idle_connection_age);
        if let Some(idle) = provider.idle_timeout {
            builder = builder.timeout_per_read(Some(idle));
        }
        let config = builder
            .tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::NativeTls)
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            .build();
        Self {
            agent: config.new_agent(),
        }
    }
}

impl std::fmt::Debug for UreqBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UreqBackend")
    }
}

impl HttpBackend for UreqBackend {
    fn open(&self, request: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
        let mut builder = self
            .agent
            .post(request.url.as_str())
            .header("Authorization", request.authorization.as_str())
            .header("Content-Type", "application/json");
        if let Some(accept) = &request.accept {
            builder = builder.header("Accept", accept.as_str());
        }
        let response = builder.send(request.body.as_str()).map_err(classify)?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(HttpFailure::status(
                status,
                error_detail(response, &request.authorization),
            ));
        }
        Ok(Box::new(TimeoutReader {
            inner: response.into_body().into_reader(),
        }))
    }

    fn interrupt(&self) {
        // Clones share the pool, so this closes the idle connections and the
        // connection of a request blocked on a read or write.
        self.agent.clone().shutdown();
    }
}

/// Maps a ureq error onto a failure the transport can report. The text is
/// ureq's own display string, which never carries request headers.
fn classify(error: ureq::Error) -> HttpFailure {
    let detail = sanitize(&error.to_string(), MAX_DETAIL_CHARS);
    match error {
        ureq::Error::StatusCode(code) => HttpFailure::status(code, detail),
        ureq::Error::Timeout(_) => HttpFailure::timeout(detail),
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::Tls(_)
        | ureq::Error::NativeTls(_)
        | ureq::Error::TlsRequired
        | ureq::Error::RequireHttpsOnly(_)
        | ureq::Error::InvalidProxyUrl => HttpFailure::connect(detail),
        _ => HttpFailure::other(detail),
    }
}

/// A short, credential-free excerpt of an error response body.
fn error_detail(response: ureq::http::Response<ureq::Body>, authorization: &str) -> String {
    let mut reader = response
        .into_body()
        .into_with_config()
        .limit(ERROR_BODY_BYTES * 2)
        .reader()
        .take(ERROR_BODY_BYTES);
    let mut bytes = Vec::new();
    let _ = reader.read_to_end(&mut bytes);
    sanitize(
        &redact(authorization, &String::from_utf8_lossy(&bytes)),
        MAX_DETAIL_CHARS,
    )
}

/// Replaces the bearer token wherever a server echoed it back.
fn redact(authorization: &str, text: &str) -> String {
    let token = authorization
        .strip_prefix("Bearer ")
        .unwrap_or(authorization)
        .trim();
    if token.is_empty() {
        text.to_owned()
    } else {
        text.replace(token, "[redacted]")
    }
}

/// Presents a ureq read timeout as `io::ErrorKind::TimedOut`. ureq wraps its
/// own error inside an `io::Error` of kind `Other`.
struct TimeoutReader<R> {
    inner: R,
}

impl<R: Read> Read for TimeoutReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Err(e) if is_timeout(&e) => {
                Err(io::Error::new(io::ErrorKind::TimedOut, "read timeout"))
            }
            other => other,
        }
    }
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<ureq::Error>()),
        Some(ureq::Error::Timeout(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_covers_the_token_only() {
        let header = "Bearer sk-test-secret";
        let text = "echo: sk-test-secret and Bearer sk-test-secret, plus sk-other";
        assert_eq!(
            redact(header, text),
            "echo: [redacted] and Bearer [redacted], plus sk-other"
        );
        assert_eq!(redact("Bearer ", "nothing"), "nothing");
    }

    #[test]
    fn failures_are_classified_without_headers() {
        assert_eq!(
            classify(ureq::Error::StatusCode(429)),
            HttpFailure::status(429, "http status: 429")
        );
        assert_eq!(
            classify(ureq::Error::HostNotFound),
            HttpFailure::connect("host not found")
        );
        let other = classify(ureq::Error::TooManyRedirects);
        assert_eq!(other.kind, super::super::http::HttpFailureKind::Other);
    }

    #[test]
    fn timeout_reader_passes_data_through() {
        let mut reader = TimeoutReader { inner: &b"abc"[..] };
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"abc");
    }

    #[test]
    fn agent_builds_without_network_and_hides_nothing() {
        let backend = UreqBackend::new(&ProviderConfig::deepseek_official());
        assert_eq!(format!("{backend:?}"), "UreqBackend");
    }
}
