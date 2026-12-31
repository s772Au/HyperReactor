//! Shared prepared image URLs for one model dispatch. A slot names a precise
//! content index in the newly assembled user message. Never search a prefix,
//! compare URL contents or interpret user strings as substitution tokens.
use super::ModelRequest;
use serde::Serialize;
use serde_json::Value;
use std::{
    any::Any,
    sync::{Arc, Weak},
};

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
    pub(super) reservations: super::capacity::Reservations,
}

/// A prepared image URL that certifies an immutable owning block for
/// sharing an already-encoded HTTP body. Only host assembly's prepared-image
/// origin implements this; plain/literal URLs never enter the cache.
pub(crate) trait PreparedImageUrl: AsRef<str> + Send + Sync + 'static {
    /// Weak identity of the owning immutable snapshot plus the image index.
    /// Creating this token never keeps the snapshot alive.
    fn prepared_origin(&self) -> OriginToken;
}

/// Weak, stable identity of one prepared image slot (an immutable
/// `Arc<PreparedBlock>` allocation plus its image index). Storing it never
/// extends the image block's lifetime. A recycled allocator address cannot
/// match: the old Weak upgrade fails once the block is gone, and a live match
/// requires both sides to upgrade to the very same Arc allocation.
#[derive(Clone)]
pub(crate) struct OriginToken {
    source: Weak<dyn Any + Send + Sync>,
    image_index: usize,
}

impl OriginToken {
    pub(crate) fn new(source: Weak<dyn Any + Send + Sync>, image_index: usize) -> Self {
        Self { source, image_index }
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        if self.image_index != other.image_index {
            return false;
        }
        match (self.source.upgrade(), other.source.upgrade()) {
            (Some(left), Some(right)) => Arc::ptr_eq(&left, &right),
            _ => false,
        }
    }
}

#[derive(Clone)]
pub(super) struct ImageSlotsKey {
    pub(super) message: usize,
    pub(super) bytes: usize,
    pub(super) slots: Vec<(usize, OriginToken)>,
}

impl ImageSlotsKey {
    pub(super) fn matches(&self, other: &Self) -> bool {
        self.message == other.message
            && self.bytes == other.bytes
            && self.slots.len() == other.slots.len()
            && self
                .slots
                .iter()
                .zip(&other.slots)
                .all(|((part, origin), (other_part, other_origin))| {
                    part == other_part && origin.same(other_origin)
                })
    }
}

#[derive(Default)]
pub(crate) struct ImageSlots {
    pub(super) message: usize,
    pub(super) bytes: usize,
    // In content order, including gaps for annotations and text.
    pub(super) urls: Vec<Slot>,
}

pub(super) struct Slot {
    pub(super) part: usize,
    url: Box<dyn AsRef<str> + Send + Sync>,
    origin: Option<OriginToken>,
}

impl ImageSlots {
    pub(crate) fn new(message: usize) -> Self {
        Self {
            message,
            bytes: 0,
            urls: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn push(
        &mut self,
        part: usize,
        bytes: usize,
        url: impl AsRef<str> + Send + Sync + 'static,
    ) {
        debug_assert!(self.urls.last().is_none_or(|slot| slot.part < part));
        self.bytes = self.bytes.saturating_add(bytes);
        self.urls.push(Slot { part, url: Box::new(url), origin: None });
    }

    /// Add a slot whose URL belongs to an immutable prepared image block.
    /// Only these slots can certify an exact body-cache key.
    pub(crate) fn push_prepared(
        &mut self,
        part: usize,
        bytes: usize,
        url: impl PreparedImageUrl,
    ) {
        debug_assert!(self.urls.last().is_none_or(|slot| slot.part < part));
        self.bytes = self.bytes.saturating_add(bytes);
        let origin = url.prepared_origin();
        self.urls.push(Slot { part, url: Box::new(url), origin: Some(origin) });
    }

    pub(super) fn is_empty(&self) -> bool {
        self.urls.is_empty()
    }

    /// A cacheable key only when every slot is certified by a prepared
    /// immutable origin. Empty, plain or literal-only slots never cache.
    pub(super) fn cache_key(&self) -> Option<ImageSlotsKey> {
        if self.urls.is_empty() {
            return None;
        }
        let slots = self
            .urls
            .iter()
            .map(|slot| Some((slot.part, slot.origin.clone()?)))
            .collect::<Option<Vec<_>>>()?;
        Some(ImageSlotsKey { message: self.message, bytes: self.bytes, slots })
    }
}

impl DispatchRequest {
    pub(crate) fn new(request: ModelRequest, images: ImageSlots) -> Self {
        Self {
            request,
            images,
            reservations: Default::default(),
        }
    }

    pub(super) fn materialize(&mut self) -> &ModelRequest {
        if !self.images.is_empty() {
            let content = &mut self.request.input[self.images.message]["content"];
            for slot in std::mem::take(&mut self.images.urls) {
                content[slot.part]["image_url"] = Value::String(slot.url.as_ref().as_ref().to_owned());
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
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.images.is_some_and(|slots| !slots.is_empty()) {
            return Err(serde::ser::Error::custom(
                "shared image input must use the typed String encoder",
            ));
        }
        self.items.serialize(serializer)
    }
}

/// Append one ordinary serde_json value to a preallocated UTF-8 String using a
/// caller-owned scratch buffer. Every non-URL field and non-slot part uses
/// serde_json's own writer so escaping, number formatting and member order stay
/// identical to `serde_json::to_string`, without per-field heap allocations.
pub(super) fn append_json<T: Serialize + ?Sized>(
    out: &mut String,
    scratch: &mut Vec<u8>,
    value: &T,
) -> Result<(), ()> {
    scratch.clear();
    serde_json::to_writer(&mut *scratch, value).map_err(|_| ())?;
    let text = std::str::from_utf8(scratch).map_err(|_| ())?;
    out.push_str(text);
    Ok(())
}

/// Safe typed string writer for the shared-slot path: plain ASCII strings without
/// quotes, backslashes, or control chars are written directly; every other valid
/// UTF-8 string goes through `serde_json::to_writer` into `scratch`.
fn append_str_json(out: &mut String, scratch: &mut Vec<u8>, text: &str) -> Result<(), ()> {
    if plain_ascii(text.as_bytes()) {
        out.push('"');
        out.push_str(text);
        out.push('"');
        Ok(())
    } else {
        append_json(out, scratch, text)
    }
}

fn plain_ascii(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |bad, &b| {
        bad | u8::from((b < 0x20) | (b >= 0x80) | (b == b'"') | (b == b'\\'))
    }) == 0
}

fn append_replace_field<F>(
    out: &mut String,
    scratch: &mut Vec<u8>,
    value: &Value,
    field: &str,
    mut replacement: F,
) -> Result<(), ()>
where
    F: FnMut(&mut String, &mut Vec<u8>) -> Result<(), ()>,
{
    let Some(object) = value.as_object().filter(|map| map.contains_key(field)) else {
        return Err(());
    };
    out.push('{');
    let mut first = true;
    for (key, member) in object {
        if !first {
            out.push(',');
        }
        first = false;
        append_str_json(out, scratch, key)?;
        out.push(':');
        if key == field {
            replacement(out, scratch)?;
        } else if let Some(s) = member.as_str() {
            append_str_json(out, scratch, s)?;
        } else {
            append_json(out, scratch, member)?;
        }
    }
    out.push('}');
    Ok(())
}

fn append_content(
    out: &mut String,
    scratch: &mut Vec<u8>,
    content: &Value,
    images: &ImageSlots,
) -> Result<(), ()> {
    let parts = content.as_array().ok_or(())?;
    let mut urls = images.urls.iter().peekable();
    out.push('[');
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        if let Some(slot) = urls.next_if(|slot| slot.part == index) {
            if part.get("type").and_then(Value::as_str) != Some("input_image")
                || part.get("image_url").and_then(Value::as_str) != Some("")
            {
                return Err(());
            }
            append_replace_field(out, scratch, part, "image_url", |out, scratch| {
                append_str_json(out, scratch, slot.url.as_ref().as_ref())
            })?;
        } else {
            append_json(out, scratch, part)?;
        }
    }
    if urls.next().is_some() {
        return Err(());
    }
    out.push(']');
    Ok(())
}

/// Append the JSON representation of input. This is the safe typed writer
/// for the only byte-carrying fields: slots replace exactly the same
/// image_url strings, in slots order, with ordinary serde_json used for
/// every other field. Malformed slot coordinates still return Err(()).
pub(super) fn append_input_json(
    out: &mut String,
    scratch: &mut Vec<u8>,
    input: &Input<'_>,
) -> Result<(), ()> {
    let Some(images) = input.images.filter(|slots| !slots.is_empty()) else {
        return append_json(out, scratch, &input.items);
    };
    let Some(message) = input
        .items
        .get(images.message)
        .filter(|item| item.get("role").and_then(Value::as_str) == Some("user"))
    else {
        return Err(());
    };
    out.push('[');
    let (before, rest) = input.items.split_at(images.message);
    for (index, item) in before.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        append_json(out, scratch, item)?;
    }
    if images.message > 0 {
        out.push(',');
    }
    append_replace_field(out, scratch, message, "content", |out, scratch| {
        append_content(out, scratch, &message["content"], images)
    })?;
    for item in &rest[1..] {
        out.push(',');
        append_json(out, scratch, item)?;
    }
    out.push(']');
    Ok(())
}

/// This is the only encoder of a Body containing shared slots. Reserve space
/// for the surviving URLs plus envelope/tools/input estimates. The hint is
/// capped, never a limit on the request or a reason to skip a budget check.
pub(super) fn encode(body: &super::request::Body<'_>) -> Result<String, ()> {
    let Some(images) = body.input.images.filter(|slots| !slots.is_empty()) else {
        return serde_json::to_string(body).map_err(|_| ());
    };
    let tools_est = body.tools_capacity_hint();
    let input_est = body.input.items.len().saturating_mul(256);
    let capacity = images
        .bytes
        .saturating_add(tools_est)
        .saturating_add(input_est)
        .saturating_add(8192)
        .min(16 * 1024 * 1024);
    body.encode_shared(capacity)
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
            self.0.send(req.body.as_str().to_owned()).unwrap();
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
    fn typed_url_writer_is_identical_to_serde_json_including_every_ascii_byte() {
        fn check(url: &str) {
            let mut encoded = String::new();
            let mut scratch = Vec::new();
            append_str_json(&mut encoded, &mut scratch, url).unwrap();
            assert_eq!(encoded, serde_json::to_string(url).unwrap());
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
    fn shared_encode_mixed_plain_escaped_duplicate_and_empty_urls_is_wire_exact_valid_utf8() {
        let cfg = provider();
        let plain = Arc::<str>::from(("data:image/jpeg;base64,".to_owned() + &"/a+".repeat(350_000)).as_str());
        let urls: [Arc<str>; 5] = [
            Arc::clone(&plain),
            Arc::<str>::from(URL),
            Arc::clone(&plain),
            Arc::<str>::from(""),
            Arc::<str>::from("q\"\\\n😀"),
        ];
        let content = vec![
            json!({"type":"input_image","image_url":"","detail":"high"}),
            json!({"type":"input_image","image_url":""}),
            json!({"type":"input_image","image_url":"","detail":"low"}),
            json!({"type":"input_image","image_url":""}),
            json!({"type":"input_image","image_url":""}),
            json!({"type":"input_text","text":"tail \" 中文 😀"}),
            json!({"type":"input_image","image_url":"literal","detail":"high"}),
        ];
        // Put the shared slots in non-adjacent positions with text and a literal between.
        let mut request = ModelRequest::new("model", "record", vec![json!({"role":"user","content":content})]);
        request.instructions = Some("instr \" / 中文".into());
        request.tools = Some(vec![json!({"type":"function","name":"t","description":"desc 😀"})]);
        let mut expected = request.clone();
        let mut slots = ImageSlots::new(0);
        let positions = [0usize, 1, 2, 3, 4];
        for (url, &part) in urls.iter().zip(positions.iter()) {
            slots.push(part, url.as_bytes().len(), Arc::clone(url));
            expected.input[0]["content"][part]["image_url"] = json!(url.as_ref());
        }
        let dispatch = DispatchRequest::new(request, slots);
        let mut body = crate::transport::request::dispatch_body(&cfg, &dispatch.request).unwrap();
        body.input.images = Some(&dispatch.images);
        let got = encode(&body).unwrap();
        let ordinary = build_body(&cfg, &expected).unwrap();
        assert_eq!(got, serde_json::to_string(&ordinary).unwrap());
        assert!(std::str::from_utf8(got.as_bytes()).is_ok());
        assert!(got.contains("literal"));
        assert!(got.len() > 2 * plain.len());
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
            dispatch.images.urls[1].part = bad_index;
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
