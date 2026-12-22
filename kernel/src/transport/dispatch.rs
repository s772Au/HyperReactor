//! Shared prepared image URLs for one model dispatch. A slot names a precise
//! content index in the newly assembled user message. Never search a prefix,
//! compare URL contents or interpret user strings as substitution tokens.
use super::ModelRequest;
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::Value;

/// Owned by one dispatch, with no public access to its incomplete JSON.
/// The host only builds shared slots when the selected transport explicitly
/// opts in via `supports_shared_dispatch`; other transports receive owned URLs
/// from assembly. If an explicit slotted dispatch reaches a non-opted-in
/// transport, its default preflight/dispatch materializes a full owned request.
/// HTTP keeps the immutable snapshots through admission and serialization.
#[doc(hidden)]
pub struct DispatchRequest {
    pub(crate) request: ModelRequest,
    pub(super) images: ImageSlots,
}

#[derive(Default)]
pub(crate) struct ImageSlots {
    message: usize,
    bytes: usize,
    // In content order, including gaps for annotations and text.
    urls: Vec<(usize, Box<dyn AsRef<str> + Send + Sync>)>,
}

impl ImageSlots {
    pub(crate) fn new(message: usize) -> Self {
        Self {
            message,
            bytes: 0,
            urls: Vec::new(),
        }
    }

    pub(crate) fn push(
        &mut self,
        part: usize,
        bytes: usize,
        url: impl AsRef<str> + Send + Sync + 'static,
    ) {
        debug_assert!(self.urls.last().is_none_or(|(prev, _)| *prev < part));
        self.bytes = self.bytes.saturating_add(bytes);
        self.urls.push((part, Box::new(url)));
    }

    pub(super) fn is_empty(&self) -> bool {
        self.urls.is_empty()
    }
}

impl DispatchRequest {
    pub(crate) fn new(request: ModelRequest, images: ImageSlots) -> Self {
        Self { request, images }
    }

    pub(super) fn materialize(&mut self) -> &ModelRequest {
        if !self.images.is_empty() {
            let content = &mut self.request.input[self.images.message]["content"];
            for (i, url) in std::mem::take(&mut self.images.urls) {
                content[i]["image_url"] = Value::String(url.as_ref().as_ref().to_owned());
            }
        }
        &self.request
    }

    pub(crate) fn into_owned(mut self) -> ModelRequest {
        self.materialize();
        self.request
    }
}

impl From<ModelRequest> for DispatchRequest {
    fn from(request: ModelRequest) -> Self {
        Self::new(request, ImageSlots::default())
    }
}

/// Serialize the original map order, including any volatile notices appended
/// after assembly. Only the URL fields at the recorded coordinates differ.
pub(super) struct Input<'a> {
    pub items: &'a [Value],
    pub images: Option<&'a ImageSlots>,
}

impl Serialize for Input<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Some(images) = self.images.filter(|slots| !slots.is_empty()) else {
            return self.items.serialize(serializer);
        };
        use serde::ser::Error;
        let Some(message) = self
            .items
            .get(images.message)
            .filter(|item| item["role"] == "user")
        else {
            return Err(S::Error::custom("missing prepared user message"));
        };
        let mut seq = serializer.serialize_seq(Some(self.items.len()))?;
        let (before, rest) = self.items.split_at(images.message);
        for item in before {
            seq.serialize_element(item)?;
        }
        seq.serialize_element(&ReplaceField(
            message,
            "content",
            Content(&message["content"], images),
        ))?;
        for item in &rest[1..] {
            seq.serialize_element(item)?;
        }
        seq.end()
    }
}

struct Content<'a>(&'a Value, &'a ImageSlots);

impl Serialize for Content<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error;
        let parts = self
            .0
            .as_array()
            .ok_or_else(|| S::Error::custom("expected user content"))?;
        let mut seq = serializer.serialize_seq(Some(parts.len()))?;
        let mut urls = self.1.urls.iter().peekable();
        for (index, part) in parts.iter().enumerate() {
            if let Some((_, url)) = urls.next_if(|(i, _)| *i == index) {
                if part["type"] != "input_image" || part["image_url"] != "" {
                    return Err(S::Error::custom("unexpected prepared image slot"));
                }
                seq.serialize_element(&ReplaceField(
                    part,
                    "image_url",
                    ImageUrl(url.as_ref().as_ref()),
                ))?;
            } else {
                seq.serialize_element(part)?;
            }
        }
        if urls.next().is_some() {
            return Err(S::Error::custom("missing prepared image slot"));
        }
        seq.end()
    }
}

struct ReplaceField<'a, T>(&'a Value, &'static str, T);

impl<T: Serialize> Serialize for ReplaceField<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error;
        let object = self
            .0
            .as_object()
            .filter(|map| map.contains_key(self.1))
            .ok_or_else(|| S::Error::custom("missing prepared image field"))?;
        let mut map = serializer.serialize_map(Some(object.len()))?;
        for (key, value) in object {
            if key == self.1 {
                map.serialize_entry(key, &self.2)?;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

// For this private HTTP representation only, serialize_bytes denotes a UTF-8
// URL. All other fields are normal serde_json values or scalar metadata.
// Most JPEG URLs are large ASCII strings. Scan them with a reduction that
// vectorizes, keeping serde_json's full escaping for every other case.
struct ImageFormatter;

fn plain_ascii(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |bad, &b| {
        bad | u8::from((b < 0x20) | (b >= 0x80) | (b == b'"') | (b == b'\\'))
    }) == 0
}

impl serde_json::ser::Formatter for ImageFormatter {
    fn write_byte_array<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        value: &[u8],
    ) -> std::io::Result<()> {
        if plain_ascii(value) {
            writer.write_all(b"\"")?;
            writer.write_all(value)?;
            writer.write_all(b"\"")
        } else {
            let url = std::str::from_utf8(value).map_err(std::io::Error::other)?;
            serde_json::to_writer(writer, url).map_err(std::io::Error::other)
        }
    }
}

struct ImageUrl<'a>(&'a str);

impl Serialize for ImageUrl<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(self.0.as_bytes())
    }
}

/// This is the only serializer of a Body containing shared slots. Reserve
/// space for the surviving URLs plus a small envelope. The hint is capped,
/// never a limit on the request or a reason to skip a budget check.
pub(super) fn encode(body: &super::request::Body<'_>) -> Result<String, ()> {
    let Some(images) = body.input.images.filter(|slots| !slots.is_empty()) else {
        return serde_json::to_string(body).map_err(|_| ());
    };
    let capacity = images.bytes.saturating_add(8192).min(16 * 1024 * 1024);
    let mut out = Vec::with_capacity(capacity);
    body.serialize(&mut serde_json::Serializer::with_formatter(
        &mut out,
        ImageFormatter,
    ))
    .map_err(|_| ())?;
    String::from_utf8(out).map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{
        CancelToken, EventSink, HttpBackend, HttpFailure, HttpRequest, HttpTransport,
        ModelCapabilities, ModelRoute, ModelRouter, ModelTransport, ProviderConfig, TransportEvent,
        build_body,
    };
    use serde_json::json;
    use std::{
        io::{Cursor, Read},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        time::Duration,
    };

    const WAIT: Duration = Duration::from_secs(10);
    const URL: &str = "data:测试/😀,line1\n\"quoted\"\\end\u{0000}";

    fn provider() -> ProviderConfig {
        ProviderConfig {
            name: "record".into(),
            endpoint: "offline".into(),
            ..ProviderConfig::deepseek_official()
        }
    }

    // Content includes equal URLs, ordinary text, volatile notices, an earlier
    // checkpoint with an image, and a separate trailing voice message.
    fn specimen(first: impl AsRef<str> + Send + Sync + 'static) -> (DispatchRequest, ModelRequest) {
        let mut request = ModelRequest::new(
            "model",
            "record",
            vec![
                json!({"role":"user","content":[{"type":"input_image","image_url":"old"}]}),
                json!({"role":"user","content":[
                    {"type":"input_text","text":"image_url"},
                    {"type":"input_image","image_url":"","detail":"low"},
                    {"type":"input_text","text":"annotation"},
                    {"type":"input_image","image_url":"literal"},
                    {"type":"input_image","image_url":"","detail":"high"},
                    {"type":"input_text","text":"notice"}
                ]}),
                json!({"role":"user","content":[{"type":"input_text","text":"voice"}]}),
            ],
        );
        request.effort = Some("low".into());
        request.max_output = Some(2000);
        request.instructions = Some("do this".into());
        request.tools = Some(vec![json!({"type":"function","name":"f"})]);
        request.tool_choice = Some("auto".into());
        let mut expected = request.clone();
        let mut slots = ImageSlots::new(1);
        slots.push(1, URL.len(), first);
        slots.push(4, URL.len(), URL);
        for i in [1, 4] {
            expected.input[1]["content"][i]["image_url"] = json!(URL);
        }
        (DispatchRequest::new(request, slots), expected)
    }

    struct Recorder(mpsc::Sender<String>);
    impl HttpBackend for Recorder {
        fn open(&self, req: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
            self.0.send(req.body.clone()).unwrap();
            Ok(Box::new(Cursor::new(b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n")))
        }
        fn interrupt(&self) {}
    }

    fn make_http() -> (HttpTransport, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel();
        let http = HttpTransport::with_backend(
            provider(),
            "offline",
            Arc::new(move || Box::new(Recorder(tx.clone()))),
        );
        (http, rx)
    }

    #[test]
    fn router_and_http_keep_slots_through_preflight_and_send_identical_bytes() {
        let (http, posts) = make_http();
        let router = ModelRouter::new(vec![ModelRoute::new(
            provider(),
            ModelCapabilities::all(),
            Arc::new(http),
        )]);
        let (mut dispatch, expected) = specimen(URL);
        router.check_dispatch(&mut dispatch).unwrap();
        assert_eq!(dispatch.images.urls.len(), 2);
        let (sink, _, _, _) = EventSink::new(|| {});
        let token = CancelToken::new();
        router.stream_dispatch(dispatch, token.clone(), sink);
        let got = posts.recv_timeout(WAIT).unwrap();
        let ordinary = build_body(&provider(), &expected).unwrap();
        assert_eq!(got, serde_json::to_string(&ordinary).unwrap());
        assert!(token.wait_acknowledged(WAIT));
    }

    #[test]
    fn shared_capability_is_explicit_opt_in_and_router_delegates_it() {
        struct Custom;
        impl ModelTransport for Custom {
            fn stream_into(&self, _: ModelRequest, cancel: CancelToken, _: EventSink) {
                cancel.acknowledge();
            }
        }
        let (http, _posts) = make_http();
        assert!(http.supports_shared_dispatch("record", "bench-model"));
        assert!(!Custom.supports_shared_dispatch("record", "bench-model"));
        let routes = vec![ModelRoute::new(provider(), ModelCapabilities::all(), Arc::new(http))];
        let router = ModelRouter::new(routes);
        assert!(router.supports_shared_dispatch("record", "bench-model"));
        assert!(!router.supports_shared_dispatch("other", "bench-model"));
        let custom = ModelRouter::new(vec![ModelRoute::new(
            provider(),
            ModelCapabilities::all(),
            Arc::new(Custom),
        )]);
        assert!(!custom.supports_shared_dispatch("record", "bench-model"));
    }

    #[test]
    fn custom_transport_checks_full_owned_input_before_dispatch() {
        struct Inspect(ModelRequest);
        impl ModelTransport for Inspect {
            fn check_request(&self, request: &ModelRequest) -> Result<(), String> {
                assert_eq!(request, &self.0);
                Ok(())
            }
            fn stream_into(&self, req: ModelRequest, cancel: CancelToken, _: EventSink) {
                assert_eq!(req, self.0);
                cancel.acknowledge();
            }
        }
        let (mut dispatch, expected) = specimen(URL);
        let router = ModelRouter::new(vec![ModelRoute::new(
            provider(),
            ModelCapabilities::all(),
            Arc::new(Inspect(expected)),
        )]);
        router.check_dispatch(&mut dispatch).unwrap();
        assert!(dispatch.images.is_empty());
        let (sink, _, _, _) = EventSink::new(|| {});
        let token = CancelToken::new();
        router.stream_dispatch(dispatch, token.clone(), sink);
        assert!(token.is_acknowledged());
    }

    #[test]
    fn route_rejection_does_not_read_shared_bytes() {
        struct Unreadable;
        impl AsRef<str> for Unreadable {
            fn as_ref(&self) -> &str {
                panic!("rejected payload accessed")
            }
        }
        let (http, posts) = make_http();
        let (mut dispatch, _) = specimen(Unreadable);
        let rule = ProviderConfig {
            max_output_tokens: Some(1),
            ..provider()
        };
        let router = ModelRouter::new(vec![ModelRoute::new(
            rule,
            ModelCapabilities::all(),
            Arc::new(http),
        )]);
        assert!(router.check_dispatch(&mut dispatch).is_err());
        assert!(posts.try_recv().is_err());
    }

    #[test]
    fn cancelling_before_or_during_encoding_never_opens_the_backend() {
        struct CancelOnRead(CancelToken, Arc<AtomicUsize>);
        impl AsRef<str> for CancelOnRead {
            fn as_ref(&self) -> &str {
                self.1.fetch_add(1, Ordering::SeqCst);
                self.0.cancel();
                URL
            }
        }
        let (http, posts) = make_http();
        for early in [true, false] {
            let cancel = CancelToken::new();
            let reads = Arc::new(AtomicUsize::new(0));
            let (mut dispatch, _) = specimen(CancelOnRead(cancel.clone(), reads.clone()));
            http.check_dispatch(&mut dispatch).unwrap();
            assert_eq!(reads.load(Ordering::SeqCst), 0);
            if early {
                cancel.cancel();
            }
            let (sink, events, _, _) = EventSink::new(|| {});
            http.stream_dispatch(dispatch, cancel.clone(), sink);
            assert!(matches!(
                events.recv_timeout(WAIT).unwrap(),
                TransportEvent::Cancelled
            ));
            assert!(cancel.wait_acknowledged(WAIT));
            assert_eq!(reads.load(Ordering::SeqCst), usize::from(!early));
            assert!(posts.try_recv().is_err());
        }
    }

    #[test]
    fn optimized_url_bytes_are_identical_to_serde_json_including_every_ascii_byte() {
        fn check(url: &str) {
            let mut encoded = Vec::new();
            ImageUrl(url)
                .serialize(&mut serde_json::Serializer::with_formatter(
                    &mut encoded,
                    ImageFormatter,
                ))
                .unwrap();
            assert_eq!(encoded, serde_json::to_vec(url).unwrap());
        }
        check("");
        check("data:image/jpeg;base64,/x+YZ==");
        check("data:含中文和表情/🌒\u{2028}/");
        check("\",\"type\":\"input_text\",\"text\":\"ignored");
        for len in [0, 1, 15, 16, 31, 32, 63, 64, 65, 127, 128] {
            let prefix = "a".repeat(len);
            for byte in 0..=127u8 {
                let url = format!("{prefix}{}+/=", char::from(byte));
                check(&url);
            }
        }
        let large = "data:image/jpeg;base64,".to_owned() + &"/a+x".repeat(150_000);
        check(&large);
        check(&format!("{large}\n"));
        assert!(plain_ascii(large.as_bytes()));
        assert!(!plain_ascii(&[0xff]));
    }

    #[test]
    fn an_invalid_dispatch_slot_refuses_encoding_instead_of_sending_empty_input() {
        let (mut dispatch, _) = specimen(URL);
        for bad_message in [0, 2, 3, usize::MAX] {
            dispatch.images.message = bad_message;
            let mut body =
                crate::transport::request::dispatch_body(&provider(), &dispatch.request).unwrap();
            body.input.images = Some(&dispatch.images);
            assert!(encode(&body).is_err());
        }
        dispatch.images.message = 1;
        for bad_index in [0usize, 3, 99] {
            // The recording slots must be in increasing order, and point to
            // a field of an image in a real message.
            dispatch.images.urls[1].0 = bad_index;
            if bad_index == 3 {
                dispatch.request.input[1]["content"][3] =
                    json!({"type":"input_text","text":"no URL here"});
            }
            let cfg = provider();
            let mut body =
                crate::transport::request::dispatch_body(&cfg, &dispatch.request).unwrap();
            body.input.images = Some(&dispatch.images);
            assert!(encode(&body).is_err());
        }
    }
}
