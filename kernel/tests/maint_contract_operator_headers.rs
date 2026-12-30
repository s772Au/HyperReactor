//! maint contract follow-up: the operator HTTP parser accepts at most 32
//! request headers and refuses the 33rd with 400 HeadersTooLarge. This is a
//! real loopback request-level regression (32 accepted, 33 refused).

use hyperreactor_kernel::{
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, scene},
    },
    operator::{OPERATOR_PATH, OperatorRuntime},
};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpStream,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

const NOW: u64 = 2_000_000;
const TOKEN: &str = "header-test-token-0123456789abcdef0123456789abcdef";

fn world() -> (Host, Arc<ManualClock>) {
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/headers", 1, 1)));
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(device);
    deps.clock = clock.clone();
    let host = Host::try_new(HostConfig::default(), deps).expect("synthetic headless host starts");
    (host, clock)
}

fn request(headers_extra: usize, port: u16) -> Vec<u8> {
    let body = "{\"op\":\"list\"}";
    // Host, Connection, Authorization, X-HRT-Operator, Content-Type and
    // Content-Length are the six required headers of a valid request.
    let mut text = format!(
        "POST {OPERATOR_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nAuthorization: Bearer {TOKEN}\r\nX-HRT-Operator: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    for index in 0..headers_extra {
        text.push_str(&format!("X-Pad-{index}: 1\r\n"));
    }
    text.push_str("\r\n");
    text.push_str(body);
    text.into_bytes()
}

fn parse_reply(raw: &[u8]) -> (u16, Value) {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP header terminator");
    let head = std::str::from_utf8(&raw[..split]).expect("ASCII HTTP headers");
    let status = head
        .lines()
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status");
    let body: Value = serde_json::from_slice(&raw[split + 4..]).expect("JSON response body");
    (status, body)
}

fn send_raw(
    host: &mut Host,
    runtime: &mut OperatorRuntime,
    clock: &ManualClock,
    raw: Vec<u8>,
) -> (u16, Value) {
    let addr = runtime.local_addr();
    let (sender, receiver) = mpsc::channel::<Vec<u8>>();
    let client = thread::spawn(move || {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
            .expect("connect to loopback operator endpoint");
        stream.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        stream.write_all(&raw).expect("write complete request");
        stream.flush().unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).expect("read complete response");
        sender.send(bytes).expect("relay response to control thread");
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let raw_reply = loop {
        runtime.poll(host, clock.now());
        match receiver.try_recv() {
            Ok(raw) => break raw,
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                panic!("operator client disconnected without a response")
            }
        }
        assert!(
            Instant::now() < deadline,
            "operator request was not answered by the Host control thread"
        );
        thread::sleep(Duration::from_millis(2));
    };
    client.join().expect("operator client thread");
    parse_reply(&raw_reply)
}

#[test]
fn operator_accepts_thirty_two_headers_and_refuses_thirty_three() {
    let (mut host, clock) = world();
    let mut runtime =
        OperatorRuntime::start(&mut host, "operator-a", TOKEN.as_bytes().to_vec(), 0)
            .expect("explicit operator runtime");
    let port = runtime.local_addr().port();

    // Six base headers plus 26 pads = exactly 32 headers: accepted and handled.
    let (status, body) = send_raw(&mut host, &mut runtime, &clock, request(26, port));
    assert_eq!(status, 200, "exactly 32 headers are within the limit: {body}");
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["operation"], json!("list"));

    // Six base headers plus 27 pads = 33 headers: refused by the worker.
    let (status, body) = send_raw(&mut host, &mut runtime, &clock, request(27, port));
    assert_eq!(status, 400, "the 33rd header is over the limit: {body}");
    assert_eq!(body, json!({"ok": false, "error": "HeadersTooLarge"}));
    runtime.shutdown(&mut host);
}
