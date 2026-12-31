//! Device adapter: the `Device` trait, the NDJSON protocol codec and the
//! stdio adapter that talks to an out-of-process device implementation.
//!
//! Owned by task T-A1. See `docs/ARCHITECTURE.md` section 7 and
//! `docs/ADAPTER-PROTOCOL.md`.
//!
//! The host owns permission, timeliness and final verification. An adapter
//! only executes what it is asked and reports what happened, in the host's
//! own clock.

mod base64;
mod clock;
mod file_url;
mod geometry;
mod protocol;
mod stdio;

pub use clock::ClockSync;
pub use base64::encode as base64_encode;
pub use file_url::local_file_url;
pub use geometry::{GeometryError, ImageGeometry};
pub use protocol::{
    ActOp, ActReply, ActRequest, ActStatus, Candidate, CandidateReply, CandidateScene, Caps,
    CaptureReply, CaptureRequest, Caret,
    DeviceMessage, DeviceRequest, Event, EventKind, Failure, Frame, Log, LogLevel, LogOrigin,
    MouseButton, Point, Rect, ReleaseRequest, Response, ResponseBody, Scale, SceneInfo, Ticket,
    Viewport, PROTOCOL,
};
pub use stdio::{SpawnError, StdioAdapter, StdioOptions};

/// A device the host can drive without ever blocking on it.
///
/// All methods return immediately and are safe to call from the host's
/// scheduling thread. Every request is answered exactly once, either by the
/// device or by the adapter itself when the device goes away; an action whose
/// outcome is unknown is reported as `uncertain` and is never replayed.
pub trait Device: Send + Sync {
    /// Queues a request and returns its correlation handle. `now_us` is the
    /// host's monotonic reading at the moment of the call. A request made
    /// after the device closed is refused at once, with the same handle.
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket;

    /// Returns everything received since the previous call. Unsolicited
    /// `event` and `estop` messages come before responses collected in the
    /// same batch; order is otherwise preserved. When a session ends, the
    /// receipts of the requests that were in flight come in ticket order and
    /// `Closed` follows them. A request sent after that is refused at once,
    /// and its refusal comes after `Closed`, in the order the requests were
    /// sent.
    fn poll(&self) -> Vec<DeviceMessage>;

    /// Withdraws requests that have not started. A request still waiting to
    /// be written is settled here as `rejected`; one already on the wire is
    /// forwarded to the device, which rejects it if it has not started.
    fn cancel(&self, tickets: &[Ticket]);

    /// Emergency stop. The message goes ahead of every request not yet
    /// written; the device stops starting actions and releases held inputs.
    fn estop(&self, reason: &str);

    /// Capabilities the device reported in `hello`.
    fn caps(&self) -> Caps;
}
