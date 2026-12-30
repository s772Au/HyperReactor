//! Regression tests for the scripted model transport's terminal contract.

use hyperreactor_kernel::transport::testing::{ScriptedTransport, Step, collect};
use hyperreactor_kernel::transport::{
    CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent,
};

#[test]
fn a_cancel_raised_during_the_terminal_event_does_not_emit_a_second_terminal() {
    let cancel = CancelToken::new();
    let waker = cancel.clone();
    // The sink's wake hook runs inside send(), before send returns. Cancelling
    // there races the terminal-event path deterministically.
    let (sink, rx, _, _) = EventSink::new(move || waker.cancel());
    let transport =
        ScriptedTransport::once(vec![Step::Event(TransportEvent::Completed { usage: None })]);
    transport.stream_into(
        ModelRequest::text("maint-wire-model", "maint-wire-provider", "hello"),
        cancel.clone(),
        sink,
    );
    let events = collect(rx);
    assert_eq!(events, vec![TransportEvent::Completed { usage: None }]);
    assert!(cancel.is_cancelled());
    assert!(cancel.is_acknowledged());
}

#[cfg(feature = "ureq")]
#[test]
fn huge_provider_timeouts_do_not_panic_agent_construction() {
    use hyperreactor_kernel::transport::{ProviderConfig, UreqBackend};
    use std::time::Duration;

    let mut provider = ProviderConfig::deepseek_official();
    provider.connect_timeout = Duration::MAX;
    provider.response_timeout = Duration::MAX;
    provider.stream_timeout = Duration::MAX;
    let backend = UreqBackend::new(&provider);
    assert_eq!(format!("{backend:?}"), "UreqBackend");
}
