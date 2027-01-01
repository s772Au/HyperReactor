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
use std::{
    io::{self, Read},
    sync::{Arc, atomic::{AtomicU64, Ordering}},
    time::Instant,
};
use ureq::unversioned::{
    resolver::DefaultResolver,
    transport::{ConnectionDetails, Connector, DefaultConnector, Transport},
};

const MAX_DETAIL_CHARS: usize = 200;
const ERROR_BODY_BYTES: u64 = 1024;

/// Time only new direct connections. Keep the upstream resolver, TCP,
/// proxy handling, TLS and certificate checks unchanged.
#[derive(Debug)]
struct TimedConnector {
    inner: DefaultConnector,
    elapsed: Arc<AtomicU64>,
}

impl Connector<()> for TimedConnector {
    type Out = Box<dyn Transport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<()>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let start = Instant::now();
        let result = self.inner.connect(details, chained)?;
        if result.is_some() && details.config.proxy().is_none() {
            let micros = start.elapsed().as_micros().clamp(1, u64::MAX as u128) as u64;
            self.elapsed.store(micros, Ordering::Release);
        }
        Ok(result)
    }
}

pub struct UreqBackend {
    elapsed: Arc<AtomicU64>,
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
                provider
                    .connect_timeout
                    .saturating_add(provider.response_timeout)
                    .saturating_add(provider.stream_timeout),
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
        Self::from_config(config)
    }

    fn from_config(config: ureq::config::Config) -> Self {
        let elapsed = Arc::new(AtomicU64::new(0));
        let connector = TimedConnector {
            inner: DefaultConnector::default(),
            elapsed: elapsed.clone(),
        };
        Self {
            elapsed,
            agent: ureq::Agent::with_parts(config, connector, DefaultResolver::default()),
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
        // A pool hit bypasses the connector. Never reuse its last sample.
        self.elapsed.store(0, Ordering::Release);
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

    fn direct_connect_us(&self) -> Option<u64> {
        let value = self.elapsed.load(Ordering::Acquire);
        (value != 0).then_some(value)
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
    fn direct_connection_is_measured_only_on_the_first_request_of_a_live_socket() {
        use std::{io::{BufRead, BufReader, Write}, net::TcpListener, time::Duration};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let timeout = Duration::from_secs(5);
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            drop(listener);
            stream.set_read_timeout(Some(timeout)).unwrap();
            let mut reader = BufReader::new(stream);
            for _ in 0..2 {
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" { break; }
                }
                let mut body = [0; 2];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(&body, b"{}");
                reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").unwrap();
            }
        });
        let config = ureq::config::Config::builder().proxy(None).timeout_global(Some(timeout)).build();
        let backend = UreqBackend::from_config(config);
        let request = HttpRequest {
            url, authorization: "local".into(), accept: None, body: "{}".into(),
        };
        for fresh in [true, false] {
            let mut body = String::new();
            backend.open(&request).unwrap().read_to_string(&mut body).unwrap();
            assert_eq!(body, "{}");
            assert_eq!(backend.direct_connect_us().is_some(), fresh);
        }
        server.join().unwrap();
    }

    #[test]
    fn short_content_length_on_a_reused_connection_is_reported_as_unexpected_eof() {
        use std::{io::{BufRead, BufReader, Read, Write}, net::TcpListener, time::Duration};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(stream);
            for (length, body) in [(2, b"{}".as_slice()), (8, b"{}".as_slice())] {
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" { break; }
                }
                let mut request_body = [0u8; 2];
                reader.read_exact(&mut request_body).unwrap();
                assert_eq!(&request_body, b"{}");
                reader.get_mut().write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n").as_bytes(),
                ).unwrap();
                reader.get_mut().write_all(body).unwrap();
                reader.get_mut().flush().unwrap();
                if length != 2 { break; }
            }
        });
        let timeout = Duration::from_secs(5);
        let config = ureq::config::Config::builder().proxy(None).timeout_global(Some(timeout)).build();
        let backend = UreqBackend::from_config(config);
        let request = HttpRequest { url, authorization: "local".into(), accept: None, body: "{}".into() };
        let mut first = String::new();
        backend.open(&request).unwrap().read_to_string(&mut first).unwrap();
        assert_eq!(first, "{}");
        let mut second = String::new();
        let error = backend.open(&request).unwrap().read_to_string(&mut second).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof, "{error:?}");
        server.join().unwrap();
    }

    #[test]
    fn short_body_on_a_fresh_connection_is_reported_as_unexpected_eof() {
        use std::{io::{BufRead, BufReader, Read, Write}, net::TcpListener, time::Duration};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" { break; }
            }
            let mut request_body = [0u8; 2];
            reader.read_exact(&mut request_body).unwrap();
            assert_eq!(&request_body, b"{}");
            reader.get_mut().write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\n{}",
            ).unwrap();
            reader.get_mut().flush().unwrap();
        });
        let timeout = Duration::from_secs(5);
        let config = ureq::config::Config::builder().proxy(None).timeout_global(Some(timeout)).build();
        let backend = UreqBackend::from_config(config);
        let request = HttpRequest { url, authorization: "local".into(), accept: None, body: "{}".into() };
        let mut body = String::new();
        let error = backend.open(&request).unwrap().read_to_string(&mut body).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof, "{error:?}");
        server.join().unwrap();
    }

    #[test]
    fn agent_builds_without_network_and_hides_nothing() {
        let backend = UreqBackend::new(&ProviderConfig::deepseek_official());
        assert_eq!(format!("{backend:?}"), "UreqBackend");
    }
}
