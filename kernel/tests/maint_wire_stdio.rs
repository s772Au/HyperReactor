//! Regression tests for the stdio adapter's line framing and timeout bounds.

use hyperreactor_kernel::adapter::*;
use std::time::{Duration, Instant};

fn node() -> String {
    std::env::var("HR_ADAPTER_TEST_NODE").unwrap_or_else(|_| "node".to_owned())
}

#[test]
fn a_line_at_the_byte_limit_fits_and_an_overlong_final_line_is_reported() {
    const LIMIT: usize = 256;
    let script = r#"
const readline = require("node:readline");
const rl = readline.createInterface({ input: process.stdin });
rl.on("line", (line) => {
  let message;
  try { message = JSON.parse(line); } catch { return; }
  if (message.type === "hello") {
    process.stdout.write(JSON.stringify({
      id: message.id, type: "hello", caps: { device: "maint-wire" }, clock_ns: 0,
    }) + "\n");
    return;
  }
  if (message.type === "scene") {
    const base = JSON.stringify({ id: message.id, type: "eval", value: "" });
    const reply = JSON.stringify({
      id: message.id, type: "eval", value: "x".repeat(LIMIT - base.length),
    });
    if (Buffer.byteLength(reply) !== LIMIT) process.exit(9);
    process.stdout.write(reply + "\n");
    // An over-long final line without a newline must be reported as dropped.
    process.stdout.write("y".repeat(LIMIT * 2), () => process.exit(0));
  }
});
"#
    .replace("LIMIT", &LIMIT.to_string());
    let options = StdioOptions {
        max_line_bytes: LIMIT,
        ..StdioOptions::default()
    };
    let adapter = StdioAdapter::spawn_with(node(), &["-e".to_owned(), script], options, 0)
        .expect("the fake device starts");
    let ticket = adapter.send(DeviceRequest::Scene, 1);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    loop {
        seen.extend(adapter.poll());
        let answered = seen.iter().any(|message| {
            matches!(message, DeviceMessage::Response(response) if response.ticket == ticket)
        });
        if answered
            && seen
                .iter()
                .any(|message| matches!(message, DeviceMessage::Closed { .. }))
        {
            break;
        }
        assert!(Instant::now() < deadline, "timed out: {seen:#?}");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        seen.iter().any(|message| matches!(
            message,
            DeviceMessage::Response(response)
                if response.ticket == ticket && matches!(response.body, ResponseBody::Eval(_))
        )),
        "the reply line of exactly {LIMIT} bytes was not accepted: {seen:#?}"
    );
    let dropped = format!("dropped a line longer than {LIMIT} bytes");
    assert!(
        seen.iter().any(|message| matches!(
            message,
            DeviceMessage::Log(log)
                if log.origin == LogOrigin::Transport && log.message.contains(&dropped)
        )),
        "the over-long final line was not reported: {seen:#?}"
    );
    assert!(
        !seen.iter().any(|message| matches!(
            message,
            DeviceMessage::Log(log) if log.message.contains("malformed JSON")
        )),
        "the over-long final line was dispatched as an empty line: {seen:#?}"
    );
    adapter.shutdown();
}

#[test]
fn huge_timeouts_do_not_panic_instant_arithmetic() {
    let fixture = format!(
        "{}/tests/fixtures/adapter-echo.mjs",
        env!("CARGO_MANIFEST_DIR")
    );
    let options = StdioOptions {
        hello_timeout: Duration::MAX,
        shutdown_timeout: Duration::MAX,
        ..StdioOptions::default()
    };
    let adapter =
        StdioAdapter::spawn_with(node(), &[fixture], options, 0).expect("the fake adapter starts");
    let ticket = adapter.send(DeviceRequest::Scene, 1);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    loop {
        seen.extend(adapter.poll());
        if seen.iter().any(|message| {
            matches!(message, DeviceMessage::Response(response) if response.ticket == ticket)
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "timed out: {seen:#?}");
        std::thread::sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    adapter.shutdown();
    assert!(adapter.is_closed());
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "shutdown waited {:?}",
        started.elapsed()
    );
}
