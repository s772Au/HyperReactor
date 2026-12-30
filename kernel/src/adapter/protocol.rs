//! NDJSON codec for the device adapter protocol.
//!
//! One line is one JSON object. Requests and responses are correlated by
//! `id`; `event`, `estop` and `log` are unsolicited. Unknown fields are
//! ignored, unknown message types are reported and never fatal, and frame
//! payloads are base64.
//!
//! See `docs/ARCHITECTURE.md` section 7 and `docs/ADAPTER-PROTOCOL.md`.

use super::base64;
use super::clock::ClockSync;
use super::geometry::ImageGeometry;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Protocol identifier exchanged in `hello`.
pub const PROTOCOL: &str = "hyperreactor-adapter/1";

/// Correlation handle of one request. The number is the wire `id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ticket(u64);

impl Ticket {
    pub const fn new(id: u64) -> Self {
        Self(id)
    }
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for Ticket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ticket {}", self.0)
    }
}

/// A point in viewport CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// A rectangle in viewport CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Pixel scale of a captured frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scale {
    Css,
    Device,
}

/// Caret rendering in a captured frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Caret {
    Initial,
    Hide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Device operations an `act` request can ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActOp {
    Click,
    Dblclick,
    Fill,
    Press,
    KeyDown,
    KeyUp,
    HoldKey,
    HoldButton,
    Move,
    Drag,
    Scroll,
    Hover,
    Focus,
    VirtualClick,
}

impl ActOp {
    pub const ALL: [ActOp; 14] = [
        ActOp::Click,
        ActOp::Dblclick,
        ActOp::Fill,
        ActOp::Press,
        ActOp::KeyDown,
        ActOp::KeyUp,
        ActOp::HoldKey,
        ActOp::HoldButton,
        ActOp::Move,
        ActOp::Drag,
        ActOp::Scroll,
        ActOp::Hover,
        ActOp::Focus,
        ActOp::VirtualClick,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ActOp::Click => "click",
            ActOp::Dblclick => "dblclick",
            ActOp::Fill => "fill",
            ActOp::Press => "press",
            ActOp::KeyDown => "key_down",
            ActOp::KeyUp => "key_up",
            ActOp::HoldKey => "hold_key",
            ActOp::HoldButton => "hold_button",
            ActOp::Move => "move",
            ActOp::Drag => "drag",
            ActOp::Scroll => "scroll",
            ActOp::Hover => "hover",
            ActOp::Focus => "focus",
            ActOp::VirtualClick => "virtual_click",
        }
    }
}

/// One device action.
///
/// Field use by operation:
/// - pointer operations take `at`, or the centre of `object_id` when `at` is
///   absent; when both are given the point must land on the object;
/// - `drag` presses on `object_id` or `from` and releases at `at`; when both
///   origins are given, `object_id` is the origin and `from` is ignored;
/// - `fill` takes `text` and either `object_id` or `at`;
/// - `press`, `key_down` and `key_up` take the key name in `text`;
/// - `hold_key` presses the key named in `text` and keeps it down until
///   `key_up`, `release` or `estop`;
/// - `hold_button` presses the button named in `text` (`left`, `right` or
///   `middle`) and keeps it down the same way;
/// - `scroll` carries its wheel delta in `text` as `"dx,dy"` (CSS pixels);
/// - `button` selects the mouse button, `hold_ms` the press or drag duration
///   and `count` the number of clicks.
/// - `focus` brings a window to the front and `virtual_click` clicks the
///   element at the target point without moving the pointer; both take
///   `window`, which the device records;
/// - `move` and `focus` take `restore`, which asks the device to put the
///   pointer or the focus back when the effect is over.
///
/// `epoch` is the scene generation the caller observed and is mandatory.
/// `ttl_ms` bounds how long the request may wait before it starts.
#[derive(Debug, Clone, PartialEq)]
pub struct ActRequest {
    pub op: ActOp,
    pub at: Option<Point>,
    pub from: Option<Point>,
    pub object_id: Option<u64>,
    pub text: Option<String>,
    pub button: Option<MouseButton>,
    pub hold_ms: Option<u64>,
    pub count: Option<u32>,
    pub epoch: u64,
    /// Scene revision the host planned the effect on. Optional on the wire
    /// for older clients; the bridge always fills it so the adapter can reject
    /// an act whose revision moved while it was queued.
    pub revision: Option<u64>,
    pub ttl_ms: Option<u64>,
    pub window: Option<u64>,
    pub restore: bool,
}

impl ActRequest {
    pub fn new(op: ActOp, epoch: u64) -> Self {
        Self {
            op,
            at: None,
            from: None,
            object_id: None,
            text: None,
            button: None,
            hold_ms: None,
            count: None,
            epoch,
            revision: None,
            ttl_ms: None,
            window: None,
            restore: false,
        }
    }

    pub fn with_object(mut self, object_id: u64) -> Self {
        self.object_id = Some(object_id);
        self
    }

    pub fn with_at(mut self, point: Point) -> Self {
        self.at = Some(point);
        self
    }

    /// The origin of a coordinate `drag`. `at` is its destination.
    pub fn with_from(mut self, point: Point) -> Self {
        self.from = Some(point);
        self
    }

    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = Some(text.into());
        self
    }

    pub fn with_button(mut self, button: MouseButton) -> Self {
        self.button = Some(button);
        self
    }

    pub fn with_hold_ms(mut self, hold_ms: u64) -> Self {
        self.hold_ms = Some(hold_ms);
        self
    }

    pub fn with_count(mut self, count: u32) -> Self {
        self.count = Some(count);
        self
    }

    pub fn with_ttl_ms(mut self, ttl_ms: u64) -> Self {
        self.ttl_ms = Some(ttl_ms);
        self
    }

    pub fn with_window(mut self, window: u64) -> Self {
        self.window = Some(window);
        self
    }

    pub fn with_restore(mut self, restore: bool) -> Self {
        self.restore = restore;
        self
    }

    /// A wheel scroll of `dx`, `dy` CSS pixels at `at` or over `object_id`.
    pub fn scroll(at: Option<Point>, object_id: Option<u64>, dx: f64, dy: f64, epoch: u64) -> Self {
        let mut request = Self::new(ActOp::Scroll, epoch);
        request.at = at;
        request.object_id = object_id;
        request.text = Some(format!("{dx},{dy}"));
        request
    }
}

/// One frame request. The default is a JPEG of the whole viewport in CSS
/// pixels with the caret shown as it is.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureRequest {
    pub roi: Option<Rect>,
    pub scale: Scale,
    pub format: String,
    pub quality: u8,
    pub caret: Caret,
}

impl Default for CaptureRequest {
    fn default() -> Self {
        Self {
            roi: None,
            scale: Scale::Css,
            format: "jpeg".to_owned(),
            quality: 90,
            caret: Caret::Initial,
        }
    }
}

/// Releases held inputs. `None` releases everything held of that kind.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReleaseRequest {
    pub keys: Option<Vec<String>>,
    pub buttons: Option<Vec<MouseButton>>,
}

impl ReleaseRequest {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn keys(keys: &[&str]) -> Self {
        Self {
            keys: Some(keys.iter().map(|k| (*k).to_owned()).collect()),
            buttons: Some(Vec::new()),
        }
    }

    pub fn buttons(buttons: &[MouseButton]) -> Self {
        Self {
            keys: Some(Vec::new()),
            buttons: Some(buttons.to_vec()),
        }
    }
}

/// A request the host can make of the device.
#[derive(Debug, Clone, PartialEq)]
pub enum DeviceRequest {
    Scene,
    Capture(CaptureRequest),
    Candidates {
        roi: Option<Rect>,
    },
    Act(ActRequest),
    Release(ReleaseRequest),
    /// A restricted DOM query: `expr` is a selector and `args` the property
    /// names to read from each match.
    Eval {
        expr: String,
        args: Vec<Value>,
    },
}

impl DeviceRequest {
    pub fn is_act(&self) -> bool {
        matches!(self, DeviceRequest::Act(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    pub w: u32,
    pub h: u32,
    pub dpr: f64,
}

/// Scene identity. `epoch` changes when the URL, title, focus, visibility or
/// viewport changes; `revision` also changes on DOM mutations.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneInfo {
    pub url: String,
    pub title: String,
    pub foreground: bool,
    pub visible: bool,
    pub viewport: Viewport,
    pub epoch: u64,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub w: u32,
    pub h: u32,
    pub format: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CaptureReply {
    pub frame: Frame,
    /// How the frame maps onto the viewport, as reported by the device.
    /// `None` when the device does not report it; the host then has no
    /// geometry for the frame and must not invent one.
    pub geometry: Option<ImageGeometry>,
    /// Host microseconds at which sampling started and finished.
    pub started_us: u64,
    pub finished_us: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub object_id: u64,
    pub kind: String,
    pub label: String,
    /// Bounding box in viewport CSS pixels.
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub selected: bool,
    /// Scene epoch in which the candidate was listed.
    pub generation: u64,
}

/// The scene a candidate listing was read in. Optional on the wire so an older
/// adapter that sends only `items` still decodes; a listing without this
/// block is not publishable to the host tool state.
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateScene {
    pub epoch: u64,
    pub revision: u64,
    /// Host monotonic microseconds mapped from the adapter's `captured_ns`.
    pub captured_us: u64,
    pub viewport: Viewport,
    /// The rectangle actually listed, in viewport CSS pixels. `None` or a full
    /// viewport rectangle means the whole viewport was listed.
    pub roi: Option<Rect>,
}

/// One `candidates` reply: the items, and the scene they were read in.
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateReply {
    pub items: Vec<Candidate>,
    pub scene: Option<CandidateScene>,
}

impl CandidateReply {
    /// A reply without scene metadata (old adapter, or a protocol fixture that
    /// has nothing trustworthy to state). Never published by the host.
    pub fn unversioned(items: Vec<Candidate>) -> Self {
        Self { items, scene: None }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActStatus {
    Applied,
    Rejected,
    Uncertain,
}

/// Receipt of one device action.
#[derive(Debug, Clone, PartialEq)]
pub struct ActReply {
    pub status: ActStatus,
    pub detail: String,
    /// Stable reason code, when the adapter supplies one.
    pub code: Option<String>,
    /// Host microseconds at which the action started and finished.
    pub started_us: u64,
    pub finished_us: u64,
}

/// A request that produced no result.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ResponseBody {
    Scene(SceneInfo),
    Capture(CaptureReply),
    Candidates(CandidateReply),
    Act(ActReply),
    /// Names of the inputs actually released, `"key:<name>"` or `"button:<name>"`.
    Release(Vec<String>),
    Eval(Value),
    Failed(Failure),
}

/// A response correlated to the request that produced it.
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub ticket: Ticket,
    /// Host microseconds passed to `Device::send`.
    pub sent_us: u64,
    pub body: ResponseBody,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    Scene,
    Dialog,
    Console,
    UserInput,
    Navigation,
    Other(String),
}

impl EventKind {
    pub fn as_str(&self) -> &str {
        match self {
            EventKind::Scene => "scene",
            EventKind::Dialog => "dialog",
            EventKind::Console => "console",
            EventKind::UserInput => "user_input",
            EventKind::Navigation => "navigation",
            EventKind::Other(kind) => kind,
        }
    }
}

/// An unsolicited device event. `data` is the whole message, so fields this
/// version does not know are preserved.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub kind: EventKind,
    pub epoch: Option<u64>,
    pub revision: Option<u64>,
    pub data: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogOrigin {
    /// Sent by the device through `log` or on its standard error.
    Adapter,
    /// Produced by the transport: malformed lines, unknown types, stray ids.
    Transport,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Log {
    pub origin: LogOrigin,
    pub level: LogLevel,
    pub message: String,
}

/// Everything the host can receive from a device.
#[derive(Debug, Clone, PartialEq)]
pub enum DeviceMessage {
    Response(Response),
    Event(Event),
    /// The device stopped itself.
    Estop {
        reason: String,
    },
    Log(Log),
    /// The stream ended. Every request sent before it is already settled.
    Closed {
        reason: String,
    },
}

/// Capabilities reported by `hello`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Caps {
    pub device: String,
    pub version: String,
    pub ops: Vec<String>,
    pub formats: Vec<String>,
    pub scales: Vec<String>,
    pub events: Vec<String>,
    /// The whole `caps` object, including fields this version does not know.
    pub raw: Value,
}

impl Caps {
    /// Missing and empty lists preserve the legacy unenumerated contract.
    /// An invalid declaration must not become a wildcard when decoded.
    pub fn supports_op(&self, op: ActOp) -> bool {
        if self.ops.is_empty() {
            return self
                .raw
                .get("ops")
                .is_none_or(|ops| ops.as_array().is_some_and(Vec::is_empty));
        }
        self.ops.iter().any(|known| known == op.as_str())
    }
}

/// One decoded line.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Decoded {
    Hello {
        id: u64,
        caps: Caps,
        clock_ns: u64,
    },
    Response {
        id: u64,
        body: ResponseBody,
    },
    /// Reply to an adapter-internal `cancel`; the host sees the per-ticket
    /// responses instead.
    Cancel {
        id: u64,
    },
    Event(Event),
    Estop {
        reason: String,
    },
    Log {
        level: LogLevel,
        message: String,
    },
    Bye,
    Unknown {
        kind: String,
        /// Set when the message carries an `id` and may be a reply.
        id: Option<u64>,
    },
    Malformed {
        message: String,
    },
}

#[derive(Serialize)]
struct SortedRect {
    height: u32,
    width: u32,
    x: i32,
    y: i32,
}

impl From<Rect> for SortedRect {
    fn from(r: Rect) -> Self {
        Self {
            height: r.height,
            width: r.width,
            x: r.x,
            y: r.y,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Wire<'a> {
    Hello {
        protocol: &'a str,
        clock_ns: u64,
    },
    Scene {},
    Capture {
        roi: Option<SortedRect>,
        scale: Scale,
        format: &'a str,
        quality: u8,
        caret: Caret,
    },
    Candidates {
        roi: Option<SortedRect>,
    },
    Act {
        op: ActOp,
        at: Option<Point>,
        from: Option<Point>,
        object_id: Option<u64>,
        text: Option<&'a str>,
        button: Option<MouseButton>,
        hold_ms: Option<u64>,
        count: Option<u32>,
        epoch: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        revision: Option<u64>,
        ttl_ms: Option<u64>,
        window: Option<u64>,
        restore: bool,
    },
    Release {
        keys: Option<&'a [String]>,
        buttons: Option<&'a [MouseButton]>,
    },
    Eval {
        expr: &'a str,
        args: &'a [Value],
    },
    Cancel {
        ids: &'a [u64],
    },
    Bye {},
    Estop {
        reason: &'a str,
    },
}

fn line(wire: Wire<'_>, id: Option<u64>) -> String {
    use std::fmt::Write;
    let mut out = serde_json::to_string(&wire).expect("wire messages are plain data");
    if let Some(id) = id {
        debug_assert!(out.ends_with('}'));
        out.pop();
        let _ = write!(out, ",\"id\":{id}}}");
    }
    out
}

pub(crate) fn encode_hello(id: u64, clock_ns: u64) -> String {
    line(
        Wire::Hello {
            protocol: PROTOCOL,
            clock_ns,
        },
        Some(id),
    )
}

pub(crate) fn encode_request(id: u64, request: &DeviceRequest) -> String {
    let wire = match request {
        DeviceRequest::Scene => Wire::Scene {},
        DeviceRequest::Capture(capture) => Wire::Capture {
            roi: capture.roi.map(SortedRect::from),
            scale: capture.scale,
            format: &capture.format,
            quality: capture.quality,
            caret: capture.caret,
        },
        DeviceRequest::Candidates { roi } => Wire::Candidates {
            roi: roi.map(SortedRect::from),
        },
        DeviceRequest::Act(act) => Wire::Act {
            op: act.op,
            at: act.at,
            from: act.from,
            object_id: act.object_id,
            text: act.text.as_deref(),
            button: act.button,
            hold_ms: act.hold_ms,
            count: act.count,
            epoch: act.epoch,
            revision: act.revision,
            ttl_ms: act.ttl_ms,
            window: act.window,
            restore: act.restore,
        },
        DeviceRequest::Release(release) => Wire::Release {
            keys: release.keys.as_deref(),
            buttons: release.buttons.as_deref(),
        },
        DeviceRequest::Eval { expr, args } => Wire::Eval { expr, args },
    };
    line(wire, Some(id))
}

pub(crate) fn encode_cancel(id: u64, ids: &[u64]) -> String {
    line(Wire::Cancel { ids }, Some(id))
}

pub(crate) fn encode_bye(id: u64) -> String {
    line(Wire::Bye {}, Some(id))
}

pub(crate) fn encode_estop(reason: &str) -> String {
    line(Wire::Estop { reason }, None)
}

fn required_object<'a>(
    object: &'a Map<String, Value>,
    name: &str,
) -> Result<&'a Map<String, Value>, String> {
    object
        .get(name)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("`{name}` is missing or is not an object"))
}

fn string(object: &Map<String, Value>, name: &str) -> Result<String, String> {
    object
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("`{name}` is missing or is not a string"))
}

fn optional_string(object: &Map<String, Value>, name: &str) -> Option<String> {
    object.get(name).and_then(Value::as_str).map(str::to_owned)
}

fn u64_field(object: &Map<String, Value>, name: &str) -> Result<u64, String> {
    object
        .get(name)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("`{name}` is missing or is not a non-negative integer"))
}

fn u32_field(object: &Map<String, Value>, name: &str) -> Result<u32, String> {
    u64_field(object, name)
        .and_then(|v| u32::try_from(v).map_err(|_| format!("`{name}` is out of range")))
}

fn i32_field(object: &Map<String, Value>, name: &str) -> Result<i32, String> {
    object
        .get(name)
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .ok_or_else(|| format!("`{name}` is missing or is not an integer in range"))
}

fn bool_field(object: &Map<String, Value>, name: &str) -> Result<bool, String> {
    object
        .get(name)
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("`{name}` is missing or is not a boolean"))
}

fn f64_field(object: &Map<String, Value>, name: &str) -> Result<f64, String> {
    object
        .get(name)
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("`{name}` is missing or is not a number"))
}

fn scene(object: &Map<String, Value>) -> Result<SceneInfo, String> {
    let viewport = required_object(object, "viewport")?;
    Ok(SceneInfo {
        url: string(object, "url")?,
        title: string(object, "title")?,
        foreground: bool_field(object, "foreground")?,
        visible: bool_field(object, "visible")?,
        viewport: Viewport {
            w: u32_field(viewport, "w")?,
            h: u32_field(viewport, "h")?,
            dpr: f64_field(viewport, "dpr")?,
        },
        epoch: u64_field(object, "epoch")?,
        revision: u64_field(object, "revision")?,
    })
}

fn capture(object: &Map<String, Value>, clock: ClockSync) -> Result<CaptureReply, String> {
    let frame = required_object(object, "frame")?;
    let encoded = frame
        .get("bytes")
        .and_then(Value::as_str)
        .ok_or_else(|| "`frame.bytes` is missing or is not a string".to_owned())?;
    let width = u32_field(frame, "w")?;
    let height = u32_field(frame, "h")?;
    let geometry = match object.get("geometry") {
        None | Some(Value::Null) => None,
        Some(value) => Some(image_geometry(value, width, height)?),
    };
    Ok(CaptureReply {
        frame: Frame {
            w: width,
            h: height,
            format: string(frame, "format")?,
            bytes: base64::decode(encoded).map_err(|e| {
                format!("`frame.bytes` is not base64 at offset {}", e.offset)
            })?,
        },
        geometry,
        started_us: clock.to_us(u64_field(object, "started_ns")?),
        finished_us: clock.to_us(u64_field(object, "finished_ns")?),
    })
}

/// The geometry of a frame. It must describe the frame that came with it:
/// an image size that differs from `frame.w` / `frame.h` is refused, because
/// the host would have to guess which of the two is right.
fn image_geometry(value: &Value, width: u32, height: u32) -> Result<ImageGeometry, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "`geometry` is not an object".to_owned())?;
    let roi = required_object(object, "roi")?;
    let origin = required_object(object, "origin_dev")?;
    let viewport = required_object(object, "viewport")?;
    let scale = match string(object, "scale")?.as_str() {
        "css" => Scale::Css,
        "device" => Scale::Device,
        other => return Err(format!("unknown geometry scale `{other}`")),
    };
    let geometry = ImageGeometry::new(
        Rect {
            x: i32_field(roi, "x")?,
            y: i32_field(roi, "y")?,
            width: u32_field(roi, "width")?,
            height: u32_field(roi, "height")?,
        },
        i32_field(origin, "x")?,
        i32_field(origin, "y")?,
        scale,
        f64_field(object, "dpr")?,
        u32_field(object, "width")?,
        u32_field(object, "height")?,
        u32_field(viewport, "w")?,
        u32_field(viewport, "h")?,
    )
    .map_err(|error| format!("`geometry` is not usable: {error}"))?;
    if geometry.width() != width || geometry.height() != height {
        return Err(format!(
            "`geometry` describes a {}x{} image, the frame is {width}x{height}",
            geometry.width(),
            geometry.height()
        ));
    }
    Ok(geometry)
}

fn candidates(object: &Map<String, Value>, clock: ClockSync) -> Result<CandidateReply, String> {
    let items = object
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| "`items` is missing or is not an array".to_owned())?;
    let items = items
        .iter()
        .map(|item| {
            let item = item.as_object().ok_or("candidate must be an object")?;
            Ok(Candidate {
                object_id: u64_field(item, "object_id")?,
                kind: string(item, "kind")?,
                label: string(item, "label")?,
                x: i32_field(item, "x")?,
                y: i32_field(item, "y")?,
                w: u32_field(item, "w")?,
                h: u32_field(item, "h")?,
                selected: bool_field(item, "selected")?,
                generation: u64_field(item, "generation")?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    // Scene metadata is all-or-nothing. A half-reported scene is a malformed
    // reply, not a reply with a missing field to guess.
    let has_scene = ["epoch", "revision", "captured_ns", "viewport"]
        .iter()
        .any(|name| object.contains_key(*name));
    let scene = if has_scene {
        let viewport = required_object(object, "viewport")?;
        let roi = match object.get("roi") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let roi = value
                    .as_object()
                    .ok_or_else(|| "`roi` must be an object or null".to_owned())?;
                Some(Rect {
                    x: i32_field(roi, "x")?,
                    y: i32_field(roi, "y")?,
                    width: u32_field(roi, "width")?,
                    height: u32_field(roi, "height")?,
                })
            }
        };
        Some(CandidateScene {
            epoch: u64_field(object, "epoch")?,
            revision: u64_field(object, "revision")?,
            captured_us: clock.to_us(u64_field(object, "captured_ns")?),
            viewport: Viewport {
                w: u32_field(viewport, "w")?,
                h: u32_field(viewport, "h")?,
                dpr: f64_field(viewport, "dpr")?,
            },
            roi,
        })
    } else {
        None
    };
    Ok(CandidateReply { items, scene })
}

fn act(object: &Map<String, Value>, clock: ClockSync) -> Result<ActReply, String> {
    let status = match string(object, "status")?.as_str() {
        "applied" => ActStatus::Applied,
        "rejected" => ActStatus::Rejected,
        "uncertain" => ActStatus::Uncertain,
        other => return Err(format!("unknown act status `{other}`")),
    };
    Ok(ActReply {
        status,
        detail: optional_string(object, "detail").unwrap_or_default(),
        code: optional_string(object, "code"),
        started_us: clock.to_us(u64_field(object, "started_ns")?),
        finished_us: clock.to_us(u64_field(object, "finished_ns")?),
    })
}

fn release(object: &Map<String, Value>) -> Result<Vec<String>, String> {
    object
        .get("released")
        .and_then(Value::as_array)
        .ok_or_else(|| "`released` is missing or is not an array".to_owned())?
        .iter()
        .map(|name| {
            name.as_str()
                .map(str::to_owned)
                .ok_or_else(|| "`released` must hold strings".to_owned())
        })
        .collect()
}

fn failure(error: &Value) -> Failure {
    match error.as_object() {
        Some(object) => Failure {
            code: optional_string(object, "code").unwrap_or_else(|| "error".to_owned()),
            message: optional_string(object, "message").unwrap_or_default(),
        },
        None => Failure {
            code: "error".to_owned(),
            message: error.to_string(),
        },
    }
}

fn response_body(kind: &str, object: &Map<String, Value>, clock: ClockSync) -> ResponseBody {
    let failed = |message: String| (None, message);
    let parsed = match object.get("error") {
        // An `act` receipt always carries a status. An error envelope in its
        // place is not a receipt this version reads, so it fails closed.
        Some(error) if kind == "act" => Err((Some(failure(error).code), failure(error).message)),
        Some(error) => return ResponseBody::Failed(failure(error)),
        None => match kind {
            "scene" => scene(object).map(ResponseBody::Scene).map_err(failed),
            "capture" => capture(object, clock)
                .map(ResponseBody::Capture)
                .map_err(failed),
            "candidates" => candidates(object, clock)
                .map(ResponseBody::Candidates)
                .map_err(failed),
            "act" => act(object, clock).map(ResponseBody::Act).map_err(failed),
            "release" => release(object)
                .map(ResponseBody::Release)
                .map_err(failed),
            "eval" => object
                .get("value")
                .cloned()
                .map(ResponseBody::Eval)
                .ok_or_else(|| (None, "`value` is missing".to_owned())),
            other => Err((None, format!("unexpected response type `{other}`"))),
        },
    };
    match parsed {
        Ok(body) => body,
        // A receipt that cannot be read leaves the effect unknown; it is never
        // reported as not applied.
        Err((code, message)) if kind == "act" => ResponseBody::Act(ActReply {
            status: ActStatus::Uncertain,
            detail: message,
            code: Some(code.unwrap_or_else(|| "protocol".to_owned())),
            started_us: 0,
            finished_us: 0,
        }),
        Err((code, message)) => ResponseBody::Failed(Failure {
            code: code.unwrap_or_else(|| "protocol".to_owned()),
            message,
        }),
    }
}

fn caps(value: Option<&Value>) -> Caps {
    let Some(object) = value.and_then(Value::as_object) else {
        return Caps::default();
    };
    let list = |name: &str| {
        object
            .get(name)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    Caps {
        device: optional_string(object, "device").unwrap_or_default(),
        version: optional_string(object, "version").unwrap_or_default(),
        ops: list("ops"),
        formats: list("formats"),
        scales: list("scales"),
        events: list("events"),
        raw: value.cloned().unwrap_or(Value::Null),
    }
}

/// Decodes one line. `clock` maps the adapter's nanosecond readings onto the
/// host timeline.
pub(crate) fn decode(line: &str, clock: ClockSync) -> Decoded {
    let value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(error) => {
            return Decoded::Malformed {
                message: format!("malformed JSON: {error}"),
            };
        }
    };
    let Some(object) = value.as_object() else {
        return Decoded::Malformed {
            message: "message is not a JSON object".to_owned(),
        };
    };
    let Some(kind) = object.get("type").and_then(Value::as_str) else {
        return Decoded::Malformed {
            message: "message has no string `type`".to_owned(),
        };
    };
    let id = match object.get("id") {
        None | Some(Value::Null) => None,
        Some(id) => match id.as_u64() {
            Some(id) => Some(id),
            None => {
                return Decoded::Malformed {
                    message: "`id` must be a non-negative integer".to_owned(),
                };
            }
        },
    };
    match kind {
        "event" => Decoded::Event(Event {
            kind: match object.get("kind").and_then(Value::as_str) {
                Some("scene") => EventKind::Scene,
                Some("dialog") => EventKind::Dialog,
                Some("console") => EventKind::Console,
                Some("user_input") => EventKind::UserInput,
                Some("navigation") => EventKind::Navigation,
                Some(other) => EventKind::Other(other.to_owned()),
                None => EventKind::Other(String::new()),
            },
            epoch: object.get("epoch").and_then(Value::as_u64),
            revision: object.get("revision").and_then(Value::as_u64),
            data: value,
        }),
        "estop" => Decoded::Estop {
            reason: optional_string(object, "reason").unwrap_or_default(),
        },
        "log" => Decoded::Log {
            level: match object.get("level").and_then(Value::as_str) {
                Some("debug") => LogLevel::Debug,
                Some("info") => LogLevel::Info,
                Some("warn") => LogLevel::Warn,
                Some("error") => LogLevel::Error,
                Some(other) => LogLevel::Other(other.to_owned()),
                None => LogLevel::Other(String::new()),
            },
            message: optional_string(object, "msg")
                .or_else(|| optional_string(object, "message"))
                .unwrap_or_default(),
        },
        "bye" => Decoded::Bye,
        "hello" => match id {
            Some(id) => match u64_field(object, "clock_ns") {
                Ok(clock_ns) => Decoded::Hello {
                    id,
                    caps: caps(object.get("caps")),
                    clock_ns,
                },
                Err(message) => Decoded::Malformed { message },
            },
            None => Decoded::Malformed {
                message: "hello without id".to_owned(),
            },
        },
        "scene" | "capture" | "candidates" | "act" | "release" | "eval" | "cancel" => {
            let Some(id) = id else {
                return Decoded::Malformed {
                    message: format!("{kind} response without id"),
                };
            };
            if kind == "cancel" {
                return Decoded::Cancel { id };
            }
            Decoded::Response {
                id,
                body: response_body(kind, object, clock),
            }
        }
        other => {
            // An unknown type with an error envelope refuses the request with
            // that id; anything else may or may not be a reply.
            if let (Some(id), Some(error)) = (id, object.get("error")) {
                return Decoded::Response {
                    id,
                    body: ResponseBody::Failed(failure(error)),
                };
            }
            Decoded::Unknown {
                kind: other.to_owned(),
                id,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn encoded(value: Value) -> String {
        serde_json::to_string(&value).unwrap()
    }

    #[test]
    fn requests_match_the_message_table() {
        let act = ActRequest::new(ActOp::Click, 7)
            .with_object(42)
            .with_button(MouseButton::Right)
            .with_hold_ms(30)
            .with_count(2)
            .with_ttl_ms(500)
            .with_window(9)
            .with_restore(true);
        let line = encode_request(9, &DeviceRequest::Act(act));
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"id": 9, "type": "act", "op": "click", "at": null, "from": null, "object_id": 42,
                   "text": null, "button": "right", "hold_ms": 30, "count": 2, "epoch": 7,
                   "ttl_ms": 500, "window": 9, "restore": true})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&encode_request(1, &DeviceRequest::Scene)).unwrap(),
            json!({"id": 1, "type": "scene"})
        );
        let capture = CaptureRequest {
            roi: Some(Rect { x: 1, y: 2, width: 3, height: 4 }),
            scale: Scale::Device,
            ..CaptureRequest::default()
        };
        assert_eq!(
            serde_json::from_str::<Value>(&encode_request(2, &DeviceRequest::Capture(capture)))
                .unwrap(),
            json!({"id": 2, "type": "capture", "roi": {"x": 1, "y": 2, "width": 3, "height": 4},
                   "scale": "device", "format": "jpeg", "quality": 90, "caret": "initial"})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&encode_request(
                3,
                &DeviceRequest::Candidates { roi: None }
            ))
            .unwrap(),
            json!({"id": 3, "type": "candidates", "roi": null})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&encode_request(
                4,
                &DeviceRequest::Release(ReleaseRequest::keys(&["Shift"]))
            ))
            .unwrap(),
            json!({"id": 4, "type": "release", "keys": ["Shift"], "buttons": []})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&encode_request(
                5,
                &DeviceRequest::Eval { expr: "button".into(), args: vec![json!("innerText")] }
            ))
            .unwrap(),
            json!({"id": 5, "type": "eval", "expr": "button", "args": ["innerText"]})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&encode_cancel(6, &[4, 8])).unwrap(),
            json!({"id": 6, "type": "cancel", "ids": [4, 8]})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&encode_bye(7)).unwrap(),
            json!({"id": 7, "type": "bye"})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&encode_estop("host stop")).unwrap(),
            json!({"type": "estop", "reason": "host stop"})
        );
        assert_eq!(
            serde_json::from_str::<Value>(&encode_hello(8, 123)).unwrap(),
            json!({"id": 8, "type": "hello", "protocol": PROTOCOL, "clock_ns": 123})
        );
    }

    #[test]
    fn scroll_carries_its_delta_in_text() {
        let request = ActRequest::scroll(Some(Point { x: 5.0, y: 6.0 }), None, 0.0, -120.0, 3);
        assert_eq!(request.text.as_deref(), Some("0,-120"));
        assert_eq!(request.op, ActOp::Scroll);
    }

    #[test]
    fn a_drag_carries_its_origin_next_to_its_destination() {
        // A coordinate drag: `from` is the origin, `at` the destination.
        let coordinate = ActRequest::new(ActOp::Drag, 5)
            .with_from(Point { x: 10.0, y: 20.0 })
            .with_at(Point { x: 300.0, y: 40.0 });
        assert_eq!(
            serde_json::from_str::<Value>(&encode_request(3, &DeviceRequest::Act(coordinate)))
                .unwrap(),
            json!({"id": 3, "type": "act", "op": "drag", "at": {"x": 300.0, "y": 40.0},
                   "from": {"x": 10.0, "y": 20.0}, "object_id": null, "text": null, "button": null,
                   "hold_ms": null, "count": null, "epoch": 5, "ttl_ms": null, "window": null,
                   "restore": false})
        );

        // An object drag is a request as it was before `from` existed: the
        // field is absent from the value and encoded as null.
        let object = ActRequest::new(ActOp::Drag, 5)
            .with_object(7)
            .with_at(Point { x: 300.0, y: 40.0 });
        assert_eq!(object.from, None);
        let wire_line = encode_request(4, &DeviceRequest::Act(object));
        assert_eq!(
            serde_json::from_str::<Value>(&wire_line).unwrap()["from"],
            Value::Null
        );
        assert!(!wire_line.contains("\"from\":{"), "{wire_line}");

        // Both origins travel together; which one counts is the device's rule.
        let both = ActRequest::new(ActOp::Drag, 5)
            .with_object(7)
            .with_from(Point { x: 10.0, y: 20.0 });
        let value = serde_json::from_str::<Value>(&encode_request(5, &DeviceRequest::Act(both)))
            .unwrap();
        assert_eq!(value["object_id"], json!(7));
        assert_eq!(value["from"], json!({"x": 10.0, "y": 20.0}));
    }

    #[test]
    fn decodes_responses_and_ignores_unknown_fields() {
        let clock = ClockSync::IDENTITY;
        let Decoded::Response { id, body: ResponseBody::Scene(scene) } = decode(
            &encoded(json!({"id": 1, "type": "scene", "url": "u", "title": "t", "foreground": true,
                            "visible": false, "viewport": {"w": 800, "h": 600, "dpr": 1.5, "extra": 1},
                            "epoch": 4, "revision": 9, "future": "ignored"})),
            clock,
        ) else {
            panic!("expected a scene response");
        };
        assert_eq!(id, 1);
        assert_eq!(
            scene,
            SceneInfo {
                url: "u".into(),
                title: "t".into(),
                foreground: true,
                visible: false,
                viewport: Viewport { w: 800, h: 600, dpr: 1.5 },
                epoch: 4,
                revision: 9,
            }
        );

        let Decoded::Response { body: ResponseBody::Capture(reply), .. } = decode(
            &encoded(json!({"id": 2, "type": "capture",
                            "frame": {"w": 2, "h": 1, "format": "jpeg", "bytes": "Zm9vYmFy"},
                            "started_ns": 5_000_000, "finished_ns": 9_000_000})),
            clock,
        ) else {
            panic!("expected a capture response");
        };
        assert_eq!(reply.frame.bytes, b"foobar");
        assert_eq!((reply.started_us, reply.finished_us), (5_000, 9_000));

        let Decoded::Response { body: ResponseBody::Candidates(reply), .. } = decode(
            &encoded(json!({"id": 3, "type": "candidates", "items": [
                {"object_id": 1, "kind": "button", "label": "Go", "x": -2, "y": 3, "w": 40, "h": 20,
                 "selected": true, "generation": 4, "hint": "x"}]})),
            clock,
        ) else {
            panic!("expected a candidates response");
        };
        assert_eq!(reply.items.len(), 1);
        assert_eq!((reply.items[0].object_id, reply.items[0].x, reply.items[0].generation), (1, -2, 4));
        assert!(reply.scene.is_none(), "an old adapter listing without scene metadata still decodes, but carries no publishable scene");
        // The new scene metadata is optional on the wire and all-or-nothing.
        let Decoded::Response { body: ResponseBody::Candidates(reply), .. } = decode(
            &encoded(json!({"id": 3, "type": "candidates", "items": [],
                "epoch": 4, "revision": 9, "captured_ns": 2_000_000,
                "viewport": {"w": 800, "h": 600, "dpr": 1.5},
                "roi": {"x": 10, "y": 20, "width": 300, "height": 200}})),
            ClockSync::IDENTITY,
        ) else {
            panic!("expected a candidates response");
        };
        let scene = reply.scene.expect("candidate scene metadata");
        assert_eq!((scene.epoch, scene.revision, scene.captured_us), (4, 9, 2_000));
        assert_eq!((scene.viewport.w, scene.viewport.h, scene.viewport.dpr), (800, 600, 1.5));
        assert_eq!(scene.roi, Some(Rect { x: 10, y: 20, width: 300, height: 200 }));
        // A partial scene block is malformed, never guessed.
        let Decoded::Response { body, .. } = decode(
            &encoded(json!({"id": 3, "type": "candidates", "items": [], "epoch": 4})),
            ClockSync::IDENTITY,
        ) else {
            panic!("expected a response");
        };
        assert!(matches!(body, ResponseBody::Failed(_)), "partial metadata fails closed");

        let Decoded::Response { body: ResponseBody::Act(reply), .. } = decode(
            &encoded(json!({"id": 4, "type": "act", "status": "rejected", "detail": "stale",
                            "code": "epoch_mismatch", "started_ns": 1_000, "finished_ns": 1_000})),
            clock,
        ) else {
            panic!("expected an act response");
        };
        assert_eq!(reply.status, ActStatus::Rejected);
        assert_eq!(reply.code.as_deref(), Some("epoch_mismatch"));

        let Decoded::Response { body: ResponseBody::Release(names), .. } = decode(
            &encoded(json!({"id": 5, "type": "release", "released": ["key:Shift"]})),
            clock,
        ) else {
            panic!("expected a release response");
        };
        assert_eq!(names, ["key:Shift"]);

        let Decoded::Response { body: ResponseBody::Eval(value), .. } = decode(
            &encoded(json!({"id": 6, "type": "eval", "value": [{"innerText": "a"}]})),
            clock,
        ) else {
            panic!("expected an eval response");
        };
        assert_eq!(value, json!([{"innerText": "a"}]));
    }

    #[test]
    fn capture_carries_the_geometry_of_its_frame() {
        let decoded = decode(
            &encoded(json!({"id": 2, "type": "capture",
                            "frame": {"w": 360, "h": 540, "format": "png", "bytes": "Zm9v"},
                            "geometry": {"roi": {"x": 780, "y": 100, "width": 240, "height": 360},
                                         "origin_dev": {"x": 1170, "y": 150}, "scale": "device",
                                         "dpr": 1.5, "width": 360, "height": 540,
                                         "viewport": {"w": 1280, "h": 720, "dpr": 1.5}},
                            "started_ns": 5_000_000, "finished_ns": 9_000_000})),
            ClockSync::IDENTITY,
        );
        let Decoded::Response { body: ResponseBody::Capture(reply), .. } = decoded else {
            panic!("expected a capture response, got {decoded:?}");
        };
        let geometry = reply.geometry.expect("the device reported a geometry");
        assert_eq!(
            geometry,
            ImageGeometry::new(
                Rect { x: 780, y: 100, width: 240, height: 360 },
                1170,
                150,
                Scale::Device,
                1.5,
                360,
                540,
                1280,
                720,
            )
            .unwrap()
        );
        // The centre of image pixel 359 is device pixel 1529, and
        // (1529 + 0.5) / 1.5 = 1019.667; (150 + 0.5) / 1.5 = 100.333.
        assert_eq!(geometry.to_viewport(359.0, 0.0), Ok((1019, 100)));
        // The old fields are untouched.
        assert_eq!((reply.frame.w, reply.frame.h), (360, 540));
        assert_eq!(reply.frame.bytes, b"foo");
        assert_eq!((reply.started_us, reply.finished_us), (5_000, 9_000));
    }

    #[test]
    fn a_capture_without_geometry_reports_none() {
        let Decoded::Response { body: ResponseBody::Capture(reply), .. } = decode(
            &encoded(json!({"id": 2, "type": "capture",
                            "frame": {"w": 2, "h": 1, "format": "jpeg", "bytes": "Zm9v"},
                            "started_ns": 0, "finished_ns": 0})),
            ClockSync::IDENTITY,
        ) else {
            panic!("expected a capture response");
        };
        assert_eq!(reply.geometry, None);
    }

    #[test]
    fn unusable_geometry_fails_the_capture() {
        let good = json!({"roi": {"x": 0, "y": 0, "width": 300, "height": 200},
                          "origin_dev": {"x": 0, "y": 0}, "scale": "css", "dpr": 1,
                          "width": 300, "height": 200, "viewport": {"w": 1280, "h": 720}});
        let mut wrong_size = good.clone();
        wrong_size["width"] = json!(600);
        let mut missing_viewport = good.clone();
        missing_viewport.as_object_mut().unwrap().remove("viewport");
        let mut missing_roi = good.clone();
        missing_roi.as_object_mut().unwrap().remove("roi");
        let mut missing_origin = good.clone();
        missing_origin.as_object_mut().unwrap().remove("origin_dev");
        let mut unknown_scale = good.clone();
        unknown_scale["scale"] = json!("physical");
        let mut zero_dpr = good.clone();
        zero_dpr["dpr"] = json!(0);
        let mut fractional_origin = good.clone();
        fractional_origin["origin_dev"]["x"] = json!(0.5);
        let mut negative_origin = good.clone();
        negative_origin["origin_dev"]["y"] = json!(-1);
        let cases = [
            ("a size that is not the frame's", wrong_size),
            ("a missing viewport", missing_viewport),
            ("a missing roi", missing_roi),
            ("a missing device origin", missing_origin),
            ("an unknown scale", unknown_scale),
            ("a device pixel ratio of zero", zero_dpr),
            ("a fractional origin", fractional_origin),
            ("a negative origin", negative_origin),
        ];
        for (name, geometry) in cases {
            let line = encoded(json!({"id": 3, "type": "capture",
                                      "frame": {"w": 300, "h": 200, "format": "jpeg", "bytes": "Zm9v"},
                                      "geometry": geometry,
                                      "started_ns": 0, "finished_ns": 0}));
            let Decoded::Response { body: ResponseBody::Failed(failure), .. } =
                decode(&line, ClockSync::IDENTITY)
            else {
                panic!("{name} must not be accepted");
            };
            assert_eq!(failure.code, "protocol", "{name}");
        }
    }

    #[test]
    fn decodes_unsolicited_messages() {
        let Decoded::Event(event) = decode(
            &encoded(json!({"type": "event", "kind": "scene", "epoch": 2, "revision": 5, "url": "u"})),
            ClockSync::IDENTITY,
        ) else {
            panic!("expected an event");
        };
        assert_eq!(event.kind, EventKind::Scene);
        assert_eq!((event.epoch, event.revision), (Some(2), Some(5)));
        assert_eq!(event.data["url"], json!("u"));

        let Decoded::Event(event) = decode(
            &encoded(json!({"type": "event", "kind": "telemetry"})),
            ClockSync::IDENTITY,
        ) else {
            panic!("expected an event");
        };
        assert_eq!(event.kind, EventKind::Other("telemetry".into()));

        assert_eq!(
            decode(&encoded(json!({"type": "estop", "reason": "panic"})), ClockSync::IDENTITY),
            Decoded::Estop { reason: "panic".into() }
        );
        assert_eq!(
            decode(&encoded(json!({"type": "log", "level": "warn", "msg": "x"})), ClockSync::IDENTITY),
            Decoded::Log { level: LogLevel::Warn, message: "x".into() }
        );
        assert_eq!(decode(&encoded(json!({"type": "bye"})), ClockSync::IDENTITY), Decoded::Bye);
    }

    #[test]
    fn reports_malformed_and_unknown_lines_without_failing() {
        let clock = ClockSync::IDENTITY;
        assert!(matches!(decode("{not json", clock), Decoded::Malformed { .. }));
        assert!(matches!(decode("[1,2]", clock), Decoded::Malformed { .. }));
        assert!(matches!(decode("{\"id\":1}", clock), Decoded::Malformed { .. }));
        assert!(matches!(
            decode(&encoded(json!({"id": "x", "type": "scene"})), clock),
            Decoded::Malformed { .. }
        ));
        assert!(matches!(
            decode(&encoded(json!({"type": "scene"})), clock),
            Decoded::Malformed { .. }
        ));
        assert_eq!(
            decode(&encoded(json!({"type": "telemetry", "id": 1})), clock),
            Decoded::Unknown { kind: "telemetry".into(), id: Some(1) }
        );
        assert_eq!(
            decode(&encoded(json!({"type": "telemetry"})), clock),
            Decoded::Unknown { kind: "telemetry".into(), id: None }
        );
        // An unknown request type refused by the device is still a response.
        assert_eq!(
            decode(
                &encoded(json!({"id": 5, "type": "telemetry", "error": {"code": "unknown_type", "message": "m"}})),
                clock
            ),
            Decoded::Response {
                id: 5,
                body: ResponseBody::Failed(Failure { code: "unknown_type".into(), message: "m".into() })
            }
        );
    }

    #[test]
    fn unreadable_receipts_fail_closed() {
        let clock = ClockSync::IDENTITY;
        // A missing field must not look like "not applied".
        let Decoded::Response { body: ResponseBody::Act(reply), .. } =
            decode(&encoded(json!({"id": 1, "type": "act", "status": "applied"})), clock)
        else {
            panic!("expected an act response");
        };
        assert_eq!(reply.status, ActStatus::Uncertain);
        assert_eq!(reply.code.as_deref(), Some("protocol"));

        let Decoded::Response { body: ResponseBody::Failed(failure), .. } = decode(
            &encoded(json!({"id": 2, "type": "capture", "error": {"code": "scene_changed", "message": "m"}})),
            clock,
        ) else {
            panic!("expected a failed response");
        };
        assert_eq!(failure.code, "scene_changed");

        let Decoded::Response { body: ResponseBody::Failed(failure), .. } = decode(
            &encoded(json!({"id": 3, "type": "capture",
                            "frame": {"w": 1, "h": 1, "format": "jpeg", "bytes": "not base64!"},
                            "started_ns": 0, "finished_ns": 0})),
            clock,
        ) else {
            panic!("expected a failed response");
        };
        assert_eq!(failure.code, "protocol");

        // An act that answers with an error envelope instead of a receipt is
        // not reported as "not applied".
        let Decoded::Response { body: ResponseBody::Act(reply), .. } = decode(
            &encoded(json!({"id": 4, "type": "act", "error": {"code": "invalid_request", "message": "m"}})),
            clock,
        ) else {
            panic!("expected an act response");
        };
        assert_eq!(reply.status, ActStatus::Uncertain);
        assert_eq!(reply.code.as_deref(), Some("invalid_request"));
    }

    #[test]
    fn hello_ops_distinguish_legacy_devices_from_unusable_declarations() {
        for (declared, click, drag) in [
            (json!({}), true, true),
            (json!({"ops":[]}), true, true),
            (json!({"ops":["click", "future_op"]}), true, false),
            (json!({"ops":["future_op"]}), false, false),
            (json!({"ops":[false, 1]}), false, false),
            (json!({"ops":"click"}), false, false),
        ] {
            let Decoded::Hello { caps, .. } = decode(
                &encoded(json!({"id":1, "type":"hello", "clock_ns":42, "caps":declared})),
                ClockSync::IDENTITY,
            ) else {
                panic!("expected hello");
            };
            assert_eq!(caps.supports_op(ActOp::Click), click, "{declared}");
            assert_eq!(caps.supports_op(ActOp::Drag), drag, "{declared}");
        }
    }

    #[test]
    fn hello_carries_caps_and_the_clock_reading() {
        let Decoded::Hello { id, caps, clock_ns } = decode(
            &encoded(json!({"id": 1, "type": "hello", "clock_ns": 77,
                            "caps": {"device": "echo", "version": "1", "ops": ["click", "drag"],
                                     "formats": ["jpeg"], "scales": ["css"], "events": ["scene"],
                                     "max_frame_bytes": 1024}})),
            ClockSync::IDENTITY,
        ) else {
            panic!("expected hello");
        };
        assert_eq!((id, clock_ns), (1, 77));
        assert_eq!(caps.device, "echo");
        assert!(caps.supports_op(ActOp::Click));
        assert!(!caps.supports_op(ActOp::Hover));
        assert_eq!(caps.raw["max_frame_bytes"], json!(1024));
    }
}
