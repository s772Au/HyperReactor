//! Offline dispatch probe. Usage: bench_image_delivery [N] [--paired] [--router] [--verify] [--eight]
//! See docs/TESTING.md for measurement boundaries. All clocks start at the
//! first delivery, including the neighboring text request in paired mode.
//! The backend emits a completed SSE response without an action. Use --verify
//! separately to parse every posted body and compare every image in order.
use hyperreactor_kernel::{
    Rights, Ring,
    contract::config::Protocol,
    host::{
        Clock, Host, HostDeps,
        config::HostConfig,
        testing::perf::{self, Probe, TimedDevice},
    },
    transport::{
        HttpBackend, HttpFailure, HttpRequest, HttpTransport, ModelCapabilities, ModelRoute,
        ModelRouter, ModelTransport, ProviderConfig,
    },
    triggers::Event,
};
use std::{
    io::Read,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
struct Timer(Arc<Probe>);
impl Clock for Timer {
    fn now_us(&self) -> u64 {
        self.0.now_us()
    }
}
#[derive(Default)]
struct Times {
    light: AtomicU64,
    open: AtomicU64,
    bytes: AtomicU64,
    verified: AtomicU64,
}
struct Recorder {
    probe: Arc<Probe>,
    t: Arc<Times>,
    expected: Arc<Vec<String>>,
    verify: bool,
}
impl HttpBackend for Recorder {
    fn open(&self, req: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
        // Fixed fixture: the small "ping" request has no images, and even
        // one prepared image is much larger. No JSON parse on timed runs.
        let neighbor = req.body.len() < 100_000 && !self.expected.is_empty();
        if neighbor {
            assert_eq!(self.t.light.swap(self.probe.now_us(), Relaxed), 0);
        } else {
            assert_eq!(self.t.open.swap(self.probe.now_us(), Relaxed), 0);
            self.t.bytes.store(req.body.len() as u64, Relaxed);
        }
        if self.verify {
            let expected = if neighbor {
                &[][..]
            } else {
                self.expected.as_slice()
            };
            verify_images(&req.body, expected);
            self.t.verified.fetch_add(1, Relaxed);
        }
        let done=b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n";
        Ok(Box::new(std::io::Cursor::new(done)))
    }
    fn interrupt(&self) {}
}

fn verify_images(body: &str, expected: &[String]) {
    let request: serde_json::Value = serde_json::from_str(body).unwrap();
    let input = request["input"].as_array().unwrap();
    let current = input.last().unwrap()["content"].as_array().unwrap();
    if expected.is_empty() {
        // A text-only Trigger must have no images, including in earlier turns.
        for item in input {
            if let Some(parts) = item["content"].as_array() {
                assert!(
                    !parts
                        .iter()
                        .any(|p| p["type"] == "input_image" || p.get("image_url").is_some()),
                    "unexpected image in text request"
                );
            }
        }
    } else {
        let urls = current.iter().filter_map(|part| {
            if part["type"] == "input_image" {
                Some(part["image_url"].as_str().expect("image URL"))
            } else {
                assert!(part.get("image_url").is_none(), "untyped image URL");
                None
            }
        });
        assert!(
            urls.eq(expected.iter().map(String::as_str)),
            "image URLs differ from prepared order"
        );
    }
}

#[cfg(test)]
fn record_neighbor(body: &str, verify: bool) -> u64 {
    let mut recorder = Recorder {
        probe: Probe::new(true),
        t: Arc::new(Times::default()),
        expected: Arc::new(vec!["main image".into()]),
        verify,
    };
    let request = HttpRequest {
        url: "record-only".into(),
        authorization: String::new(),
        accept: None,
        body: body.into(),
    };
    recorder.open(&request).unwrap();
    recorder.t.verified.load(Relaxed)
}

#[test]
fn verification_counts_the_text_neighbor_and_timing_skips_parsing() {
    let text = r#"{"input":[{"content":[{"type":"input_text","text":"ping"}]}]}"#;
    assert_eq!(record_neighbor(text, true), 1);
    assert_eq!(record_neighbor("unparsed", false), 0);
}

#[test]
#[should_panic(expected = "unexpected image in text request")]
fn verification_rejects_images_in_a_small_neighbor_request() {
    record_neighbor(
        r#"{"input":[
            {"content":[{"type":"input_image","image_url":"unexpected"}]},
            {"content":[{"type":"input_text","text":"ping"}]}
        ]}"#,
        true,
    );
}

#[test]
#[should_panic(expected = "image URLs differ from prepared order")]
fn verification_rejects_reordered_main_images() {
    verify_images(
        r#"{"input":[{"content":[
            {"type":"input_image","image_url":"second"},
            {"type":"input_image","image_url":"first"}
        ]}]}"#,
        &["first".into(), "second".into()],
    );
}

fn settle(h: &mut Host, p: &Probe, done: impl Fn(&Host) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let stop = h.stop_handle();
    loop {
        let seen = stop.generation();
        h.step(p.now_us());
        if done(h) {
            return;
        }
        assert!(Instant::now() < deadline, "round did not settle");
        stop.wait(Some(Duration::from_millis(1)), seen);
    }
}
fn run(n: usize, images: usize, options: &Options) {
    let verify = options.verify;
    let p = Probe::new(true);
    let t = Arc::new(Times::default());
    let prepared = perf::prepared_images(images, 1280, 720, 90);
    let expected = Arc::new(
        prepared
            .iter()
            .map(|im| im.url.clone())
            .collect::<Vec<String>>(),
    );
    let min_body = expected.iter().map(String::len).sum::<usize>();
    let b = p.clone();
    let bt = t.clone();
    let provider = ProviderConfig {
        name: "probe".to_owned(),
        endpoint: "record-only".to_owned(),
        ..ProviderConfig::deepseek_official()
    };
    let http = HttpTransport::with_backend(
        provider.clone(),
        "offline",
        Arc::new(move || {
            Box::new(Recorder {
                probe: b.clone(),
                t: bt.clone(),
                expected: expected.clone(),
                verify,
            })
        }),
    );
    let mut deps = HostDeps::new(Arc::new(TimedDevice::recording(p.clone())));
    deps.clock = Arc::new(Timer(p.clone()));
    let http: Arc<dyn ModelTransport + Send + Sync> = Arc::new(http);
    deps.model = Some(if options.router {
        Arc::new(ModelRouter::new(vec![ModelRoute::new(
            provider,
            ModelCapabilities::legacy(),
            http,
        )]))
    } else {
        http
    });
    let mut cfg = HostConfig::default();
    cfg.concurrency.slots = 4;
    cfg.tools.enabled = false;
    let mut h = Host::new(cfg, deps);
    settle(&mut h, &p, |h| h.scene().observed);
    let feeds = if images > 0 {
        vec![perf::latest_feed(0)]
    } else {
        Vec::new()
    };
    let mut trigger = perf::model_trigger(
        None,
        "bench",
        Protocol::Functions,
        "bench-model",
        feeds,
        1,
        "look at the screen",
    );
    trigger.inference.provider = Some("probe".into());
    let handle = h
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), p.now_us())
        .unwrap();
    if images > 0 {
        h.stage_for_live(perf::staged_block(prepared, p.now_us()));
    }
    let paired = images > 0 && options.paired;
    if paired {
        let mut light = perf::model_trigger(
            None,
            "light",
            Protocol::Functions,
            "bench-model",
            Vec::new(),
            1,
            "ping",
        );
        light.inference.provider = Some("probe".into());
        h.register(1, Ring::Reactor, Rights::ALL, Arc::new(light), p.now_us())
            .unwrap();
    }
    for i in 0..n {
        let start = p.now_us();
        assert_eq!(
            h.deliver(
                Event::ExternalChannel {
                    channel: "bench".to_owned()
                },
                start
            ),
            1,
            "image delivery refused at iteration {i}, state {:?}",
            h.harness().kernel().state(handle)
        );
        let stream = p.now_us();
        if paired {
            assert_eq!(
                h.deliver(
                    Event::ExternalChannel {
                        channel: "light".to_owned()
                    },
                    stream
                ),
                1
            );
        }
        settle(&mut h, &p, |h| {
            h.rounds().is_empty() && h.llm_rounds().is_empty()
        });
        let end = p.now_us();
        let light = t.light.swap(0, Relaxed);
        assert_eq!(paired, light > 0);
        let light_us = light.saturating_sub(start);
        let open = t.open.swap(0, Relaxed);
        let bytes = t.bytes.load(Relaxed);
        assert!(
            stream >= start && open >= start && end >= open && bytes >= min_body as u64,
            "bad clock or missing dispatch: {start} {stream} {open} {end} {bytes},{light_us}"
        );
        if verify {
            assert_eq!(t.verified.swap(0, Relaxed), 1 + u64::from(paired));
        }
        println!(
            "{images},{i},{},{},{},{bytes},{light_us}",
            stream - start,
            open - start,
            end - start
        );
    }
    h.shutdown();
}
#[derive(Default)]
struct Options {
    paired: bool,
    router: bool,
    verify: bool,
    eight: bool,
}

fn main() -> Result<(), &'static str> {
    const USAGE: &str =
        "bench_image_delivery [positive count] [--paired] [--router] [--verify] [--eight]";
    let mut options = Options::default();
    let mut count = None;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--paired" => options.paired = true,
            "--router" => options.router = true,
            "--verify" => options.verify = true,
            "--eight" => options.eight = true,
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ if count.is_none() => {
                count = Some(arg.parse::<usize>().ok().filter(|n| *n > 0).ok_or(USAGE)?)
            }
            _ => return Err(USAGE),
        }
    }
    println!("images,iteration,deliver_us,open_us,settle_us,body_bytes,light_us");
    for images in [0, 1, 8] {
        if !options.eight || images == 8 {
            run(count.unwrap_or(10), images, &options)
        }
    }
    Ok(())
}
