//! W4.5 real wall-clock diagnostic at 1280x720 (not a replacement for the
//! acceptance suite). It drives the real `Host` with `MonotonicClock`, a
//! synthetic 720p device that delivers raw frames after a real capture
//! latency, and the real encoder pool (JPEG/Base64, plus flow when asked).
//! It prints one W45ROUND line per assembled round and one W45WALL summary
//! line per (fps, format group). Missing/aborted rounds are printed as they
//! happen; the tool never lowers the requested FPS or hides a failure.
//!
//! cargo run --offline --release --all-features --example w45_wall_clock -- \
//!   --rounds 12 --lead-us 30000 --delay-us 15000 --window-ms 200 --period-ms 400
use hyperreactor_kernel::{
    Rights, Ring,
    adapter::{
        self, ActReply, ActStatus, CandidateReply, Caps, CaptureReply, CaptureRequest, Device, DeviceMessage,
        DeviceRequest, Frame, ImageGeometry, Rect, Response, ResponseBody, Ticket,
    },
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, FeedSpec as ContractFeed, FeedWindow, Protocol, RenewMode, RpmClass,
            SourceKind, TargetKind,
        },
    },
    host::{
        Clock, Host, HostDeps, MonotonicClock,
        config::HostConfig,
        testing::{RecordingOutput, scene},
    },
    obs::EventKind,
    security::{Mode as SecurityMode, Policy as SecurityPolicy, Rule},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;

struct Pending {
    ticket: Ticket,
    request: CaptureRequest,
    started_us: u64,
    ready_at: Instant,
}

struct DevState {
    scene: adapter::SceneInfo,
    next_ticket: u64,
    pending: Vec<Pending>,
    messages: VecDeque<DeviceMessage>,
    captures: u64,
    sequence: u64,
    gen_ns_total: u128,
    gen_calls: u64,
}

struct WallDevice {
    state: Mutex<DevState>,
    delay: Duration,
}

impl WallDevice {
    fn new(scene: adapter::SceneInfo, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(DevState {
                scene,
                next_ticket: 0,
                pending: Vec::new(),
                messages: VecDeque::new(),
                captures: 0,
                sequence: 0,
                gen_ns_total: 0,
                gen_calls: 0,
            }),
            delay,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DevState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn captures(&self) -> u64 {
        self.lock().captures
    }

    fn generation_us_avg(&self) -> u64 {
        let state = self.lock();
        if state.gen_calls == 0 {
            0
        } else {
            (state.gen_ns_total / state.gen_calls as u128 / 1_000) as u64
        }
    }
}

fn raw_frame(sequence: u64) -> Vec<u8> {
    let mut out = vec![0u8; WIDTH as usize * HEIGHT as usize * 4];
    for pixel in out.chunks_exact_mut(4) {
        pixel.copy_from_slice(&[24, 28, 36, 255]);
    }
    let side = 128u32;
    let span = WIDTH - side - 24;
    let x0 = 8 + (sequence as u32).wrapping_mul(11) % span;
    let y0 = (HEIGHT - side) / 2;
    for dy in 0..side {
        let y = y0 + dy;
        for dx in 0..side {
            let x = x0 + dx;
            let i = ((y * WIDTH + x) * 4) as usize;
            let r = 150 + (x * 7 + y * 3) % 80;
            let g = 130 + (x * 5 + y * 11) % 80;
            let b = 50 + (x + y) % 70;
            out[i] = r as u8;
            out[i + 1] = g as u8;
            out[i + 2] = b as u8;
            out[i + 3] = 255;
        }
    }
    out
}

impl Device for WallDevice {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        let mut state = self.lock();
        state.next_ticket += 1;
        let ticket = Ticket::new(state.next_ticket);
        match request {
            DeviceRequest::Scene => {
                let scene = state.scene.clone();
                state.messages.push_back(DeviceMessage::Response(Response {
                    ticket,
                    sent_us: now_us,
                    body: ResponseBody::Scene(scene),
                }));
            }
            DeviceRequest::Capture(capture) => {
                state.captures += 1;
                state.pending.push(Pending {
                    ticket,
                    request: capture,
                    started_us: now_us,
                    ready_at: Instant::now() + self.delay,
                });
            }
            DeviceRequest::Candidates { .. } => state.messages.push_back(DeviceMessage::Response(Response {
                ticket,
                sent_us: now_us,
                body: ResponseBody::Candidates(CandidateReply::unversioned(Vec::new())),
            })),
            DeviceRequest::Eval { .. } => state.messages.push_back(DeviceMessage::Response(Response {
                ticket,
                sent_us: now_us,
                body: ResponseBody::Eval(serde_json::Value::Null),
            })),
            DeviceRequest::Release(_) => state.messages.push_back(DeviceMessage::Response(Response {
                ticket,
                sent_us: now_us,
                body: ResponseBody::Release(Vec::new()),
            })),
            DeviceRequest::Act(_) => state.messages.push_back(DeviceMessage::Response(Response {
                ticket,
                sent_us: now_us,
                body: ResponseBody::Act(ActReply {
                    status: ActStatus::Applied,
                    detail: String::new(),
                    code: None,
                    started_us: now_us,
                    finished_us: now_us,
                }),
            })),
        }
        ticket
    }

    fn poll(&self) -> Vec<DeviceMessage> {
        let mut state = self.lock();
        let now = Instant::now();
        let mut index = 0;
        while index < state.pending.len() {
            if state.pending[index].ready_at <= now {
                let pending = state.pending.remove(index);
                state.sequence += 1;
                let sequence = state.sequence;
                let roi = pending.request.roi.unwrap_or(Rect {
                    x: 0,
                    y: 0,
                    width: WIDTH,
                    height: HEIGHT,
                });
                let geometry = ImageGeometry::new(
                    roi,
                    roi.x,
                    roi.y,
                    pending.request.scale,
                    1.0,
                    roi.width,
                    roi.height,
                    WIDTH,
                    HEIGHT,
                )
                .ok();
                let gen_start = Instant::now();
                let bytes = raw_frame(sequence);
                state.gen_ns_total += gen_start.elapsed().as_nanos();
                state.gen_calls += 1;
                let frame = Frame {
                    w: roi.width,
                    h: roi.height,
                    format: "raw".to_owned(),
                    bytes,
                };
                state.messages.push_back(DeviceMessage::Response(Response {
                    ticket: pending.ticket,
                    sent_us: pending.started_us,
                    body: ResponseBody::Capture(CaptureReply {
                        frame,
                        geometry,
                        started_us: pending.started_us,
                        finished_us: pending.started_us,
                    }),
                }));
            } else {
                index += 1;
            }
        }
        state.messages.drain(..).collect()
    }

    fn cancel(&self, _tickets: &[Ticket]) {}

    fn estop(&self, _reason: &str) {}

    fn caps(&self) -> Caps {
        Caps {
            device: "w45-wall-synthetic".to_owned(),
            version: "1".to_owned(),
            ops: Vec::new(),
            formats: vec!["raw".to_owned()],
            scales: vec!["device".to_owned(), "css".to_owned()],
            events: Vec::new(),
            raw: serde_json::Value::Null,
        }
    }
}

fn open_policy() -> SecurityPolicy {
    let mut policy = SecurityPolicy::default();
    for rule in [
        Rule::TargetIdentity,
        Rule::HitTestMissing,
        Rule::HitTestFailed,
        Rule::UnidentifiedTarget,
    ] {
        policy.set(rule, SecurityMode::Off);
    }
    policy
}

struct Options {
    rounds: u32,
    lead_us: u64,
    delay_us: u64,
    window_ms: u64,
    period_ms: u64,
    fps: Vec<f64>,
    modes: Vec<(&'static str, Vec<&'static str>)>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            rounds: 12,
            lead_us: 30_000,
            delay_us: 15_000,
            window_ms: 200,
            period_ms: 400,
            fps: vec![10.0, 20.0, 30.0, 50.0],
            modes: vec![("deterministic_raw", vec!["raw"]), ("real_encoder_raw_flow", vec!["raw", "flow"])],
        }
    }
}

fn trigger_config(period_ms: u64, window_ms: u64, fps: f64, formats: &[&str]) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(1_000);
    config.source.period_ms = Some(period_ms);
    config.limits.budget.rpm_class = RpmClass::Reserved;
    // Recurring model rounds need auto renewal; max_fires None keeps the
    // periodic Trigger firing for the whole wall-clock run.
    config.limits.max_fires = None;
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "w45 wall clock diagnostic".to_owned(),
        ..BlockSpec::default()
    }];
    config.capture.feeds = vec![ContractFeed {
        id: 1,
        window: FeedWindow {
            preroll_ms: Some(window_ms),
            fps: Some(fps),
            ..FeedWindow::default()
        },
        formats: formats.iter().map(|name| (*name).to_owned()).collect(),
        ..ContractFeed::default()
    }];
    config.schedule.max_inflight = Some(1);
    config.context.follow = false;
    config
}

fn value_arg(args: &mut impl Iterator<Item = String>, name: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{name} needs a value"))
}

fn number_arg(args: &mut impl Iterator<Item = String>, name: &str) -> Result<u64, String> {
    let raw = value_arg(args, name)?;
    raw.parse::<u64>()
        .map_err(|_| format!("{name} needs a non-negative integer, got {raw:?}"))
}

fn positive_arg(args: &mut impl Iterator<Item = String>, name: &str) -> Result<u64, String> {
    let value = number_arg(args, name)?;
    if value == 0 {
        return Err(format!("{name} must be positive"));
    }
    Ok(value)
}

fn parse_options() -> Options {
    match parse_options_from(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}");
            eprintln!("usage: w45_wall_clock [--rounds N] [--lead-us N] [--delay-us N] [--window-ms N] [--period-ms N] [--fps LIST] [--modes LIST]");
            std::process::exit(2);
        }
    }
}

fn parse_options_from(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--rounds" => {
                let raw = value_arg(&mut args, "--rounds")?;
                let rounds = raw
                    .parse::<u32>()
                    .map_err(|_| format!("--rounds needs a positive integer, got {raw:?}"))?;
                if rounds == 0 {
                    return Err("--rounds must be positive".into());
                }
                options.rounds = rounds;
            }
            "--lead-us" => options.lead_us = number_arg(&mut args, "--lead-us")?,
            "--delay-us" => options.delay_us = number_arg(&mut args, "--delay-us")?,
            "--window-ms" => options.window_ms = number_arg(&mut args, "--window-ms")?,
            "--period-ms" => options.period_ms = positive_arg(&mut args, "--period-ms")?,
            "--fps" => {
                let text = value_arg(&mut args, "--fps")?;
                let mut fps = Vec::new();
                for value in text.split(',') {
                    let parsed = value.parse::<f64>().map_err(|_| {
                        format!("--fps needs finite positive numbers, got {value:?}")
                    })?;
                    if !parsed.is_finite() || parsed <= 0.0 {
                        return Err(format!(
                            "--fps needs finite positive numbers, got {value:?}"
                        ));
                    }
                    fps.push(parsed);
                }
                options.fps = fps;
            }
            "--modes" => {
                let text = value_arg(&mut args, "--modes")?;
                let mut modes = Vec::new();
                for name in text.split(',') {
                    modes.push(match name {
                        "raw" => ("deterministic_raw", vec!["raw"]),
                        "raw+flow" => ("real_encoder_raw_flow", vec!["raw", "flow"]),
                        other => return Err(format!("unknown mode {other}")),
                    });
                }
                options.modes = modes;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(options)
}

fn main() {
    let options = parse_options();
    println!(
        "W45WALL_ENV width={WIDTH} height={HEIGHT} clock=MonotonicClock delay_us={} lead_us={} window_ms={} period_ms={} rounds={} logical_cpus={}",
        options.delay_us,
        options.lead_us,
        options.window_ms,
        options.period_ms,
        options.rounds,
        thread::available_parallelism().map_or(1, |count| count.get()),
    );
    for (mode, formats) in &options.modes {
        for &fps in &options.fps {
            let mut scene = scene("https://example.com/w45-wall-clock", 1, 1);
            scene.viewport = adapter::Viewport { w: WIDTH, h: HEIGHT, dpr: 1.0 };
            let device = WallDevice::new(scene, Duration::from_micros(options.delay_us));
            let transport = ScriptedTransport::repeating(vec![Step::Event(TransportEvent::Completed { usage: None })]);
            let mut config = HostConfig::default();
            config.tools.enabled = false;
            config.concurrency.slots = 8;
            config.security.policy = open_policy();
            config.preroll.lead_us = options.lead_us;
            config.preroll.retention_us = 2_000_000;
            let clock = Arc::new(MonotonicClock::new());
            let mut deps = HostDeps::new(device.clone());
            deps.model = Some(Arc::new(transport.clone()));
            deps.clock = clock.clone();
            deps.output = Arc::new(RecordingOutput::new());
            let mut host = Host::new(config, deps);
            let trigger = trigger_config(options.period_ms, options.window_ms, fps, formats);
            host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), clock.now_us())
                .expect("the periodic wall-clock Trigger registers");
            for _ in 0..2_000 {
                if host.scene().observed {
                    break;
                }
                host.step(clock.now_us());
                thread::sleep(Duration::from_micros(200));
            }
            assert!(host.scene().observed, "the synthetic device reported its scene");
            let started_wall = Instant::now();
            let run_for = Duration::from_millis(
                1_000u64
                    .saturating_add(
                        u64::from(options.rounds.saturating_sub(1))
                            .saturating_mul(options.period_ms),
                    )
                    .saturating_add(300),
            );
            // (deadline_us -> (observed_now_us, submitted_us, complete, missing))
            let mut prepared_seen: BTreeMap<u64, (u64, u64, bool, usize)> = BTreeMap::new();
            while started_wall.elapsed() < run_for {
                let now = clock.now_us();
                host.step(now);
                for block in host.preroll().prepared() {
                    prepared_seen.entry(block.deadline_us).or_insert((now, block.prepared_us, block.complete, block.missing.len()));
                }
                thread::sleep(Duration::from_micros(200));
            }
            let wall_ms = started_wall.elapsed().as_millis();
            let events = host.bus().snapshot(0);
            let count = |kind: EventKind| events.iter().filter(|event| event.kind == kind).count();
            let started = count(EventKind::RoundStarted);
            let committed = count(EventKind::RoundCommitted);
            let aborted = count(EventKind::RoundAborted);
            let assembled: Vec<_> = events.iter().filter(|event| event.kind == EventKind::RoundAssembled).collect();
            let (mut planned, mut filled, mut unique, mut missing, mut ready_hits, mut post_encodes) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
            let mut complete_rounds = 0u32;
            for (index, event) in assembled.iter().enumerate() {
                let media = event.data["media"].as_array().and_then(|items| items.first()).cloned().unwrap_or(serde_json::Value::Null);
                let number = |key: &str| media[key].as_u64().unwrap_or(0);
                let complete = media["complete"].as_bool().unwrap_or(false);
                planned += number("planned");
                filled += number("filled");
                unique += number("unique");
                missing += number("missing");
                ready_hits += number("ready_hits");
                post_encodes += number("post_trigger_encodes");
                if complete {
                    complete_rounds += 1;
                }
                println!(
                    "W45ROUND mode={mode} fps={fps} lead_us={} delay_us={} round={index} at_us={} complete={complete} planned={} filled={} unique={} missing={} ready_hits={} post_trigger_encodes={}",
                    options.lead_us,
                    options.delay_us,
                    event.at_us,
                    number("planned"),
                    number("filled"),
                    number("unique"),
                    number("missing"),
                    number("ready_hits"),
                    number("post_trigger_encodes"),
                );
            }
            let ready = host.preroll().ready_stats();
            let captured: Vec<_> = events.iter().filter(|event| event.kind == EventKind::FrameCaptured).collect();
            let capture_latency = |event: &&hyperreactor_kernel::obs::ObsEvent| {
                event.at_us.saturating_sub(event.data["captured_us"].as_u64().unwrap_or(event.at_us))
            };
            let capture_latencies: Vec<u64> = captured.iter().map(capture_latency).collect();
            let capture_avg = if capture_latencies.is_empty() { 0 } else { capture_latencies.iter().sum::<u64>() / capture_latencies.len() as u64 };
            let selected: Vec<_> = events.iter().filter(|event| event.kind == EventKind::FrameSelected && event.data["deadline_us"].is_u64()).collect();
            let lead_vals: Vec<u64> = selected.iter().filter_map(|event| event.data["deadline_us"].as_u64().map(|deadline| deadline.saturating_sub(event.at_us))).collect();
            let lead_avg = if lead_vals.is_empty() { 0 } else { lead_vals.iter().sum::<u64>() / lead_vals.len() as u64 };
            let selected_complete = selected.iter().filter(|event| event.data["complete"].as_bool().unwrap_or(false)).count();
            let prepared_blocks: Vec<&(u64, u64, bool, usize)> = prepared_seen.values().collect();
            let encode_obs: Vec<u64> = prepared_blocks.iter().map(|(observed, submitted, _, _)| observed.saturating_sub(*submitted)).collect();
            let encode_avg = if encode_obs.is_empty() { 0 } else { encode_obs.iter().sum::<u64>() / encode_obs.len() as u64 };
            let ready_in_time = prepared_seen.iter().filter(|(deadline, (observed, _, _, _))| observed < *deadline).count();
            let ready_late = prepared_seen.len() - ready_in_time;
            let margins: Vec<i64> = prepared_seen.iter().map(|(deadline, (observed, _, _, _))| *deadline as i64 - *observed as i64).collect();
            let margin_avg = if margins.is_empty() { 0 } else { margins.iter().sum::<i64>() / margins.len() as i64 };
            let observed_complete = prepared_blocks.iter().filter(|(_, _, complete, _)| *complete).count();
            println!(
                "W45STAGES mode={mode} fps={fps} captured={} capture_latency_us_avg={capture_avg} capture_latency_us_min={} capture_latency_us_max={} gen_avg_us={} selected={} selected_complete={} submit_lead_us_avg={lead_avg} submit_lead_us_min={} submit_lead_us_max={} prepared_blocks={} prepared_complete={observed_complete} observed_before_deadline={ready_in_time} observed_late={ready_late} submit_to_observed_us_avg={encode_avg} submit_to_observed_us_min={} submit_to_observed_us_max={} deadline_margin_us_avg={margin_avg} deadline_margin_us_min={} deadline_margin_us_max={} missing_prepared={}",
                captured.len(),
                capture_latencies.iter().min().copied().unwrap_or(0),
                capture_latencies.iter().max().copied().unwrap_or(0),
                device.generation_us_avg(),
                selected.len(),
                selected_complete,
                lead_vals.iter().min().copied().unwrap_or(0),
                lead_vals.iter().max().copied().unwrap_or(0),
                prepared_seen.len(),
                encode_obs.iter().min().copied().unwrap_or(0),
                encode_obs.iter().max().copied().unwrap_or(0),
                margins.iter().min().copied().unwrap_or(0),
                margins.iter().max().copied().unwrap_or(0),
                prepared_blocks.iter().filter(|(_, _, complete, missing)| !*complete || *missing > 0).count(),
            );
            println!(
                "W45WALL mode={mode} fps={fps} lead_us={} delay_us={} rounds={} started={started} assembled={} committed={committed} aborted={aborted} complete_rounds={complete_rounds} planned={planned} filled={filled} unique={unique} missing={missing} ready_hits={ready_hits} post_trigger_encodes={post_encodes} image_url_calls={} captures={} requests={} ready_store_hits={} ready_store_misses={} ready_store_rejected={} missing_events={} dropped_events={} wall_ms={wall_ms}",
                options.lead_us,
                options.delay_us,
                options.rounds,
                assembled.len(),
                host.image_url_calls(),
                device.captures(),
                transport.requests().len(),
                ready.hits,
                ready.misses,
                ready.rejected,
                count(EventKind::FrameMissing),
                count(EventKind::FrameDropped),
            );
            for (kind, label) in [(EventKind::FrameMissing, "missing"), (EventKind::FrameDropped, "dropped")] {
                let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
                for event in events.iter().filter(|event| event.kind == kind) {
                    let reason = event.data["reason"].as_str().unwrap_or("(no reason field)").to_owned();
                    *reasons.entry(reason).or_default() += 1;
                }
                if !reasons.is_empty() {
                    let text: Vec<String> = reasons.iter().map(|(reason, count)| format!("{count}x {reason}")).collect();
                    println!("W45REASONS mode={mode} fps={fps} kind={label} {}", text.join(" | "));
                }
            }
            drop(host);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options, String> {
        parse_options_from(args.iter().map(|arg| (*arg).to_owned()))
    }

    #[test]
    fn parses_defaults_and_overrides() {
        let options = parse(&[]).expect("defaults parse");
        assert_eq!(options.rounds, 12);
        assert_eq!(options.lead_us, 30_000);
        assert_eq!(options.delay_us, 15_000);
        assert_eq!(options.window_ms, 200);
        assert_eq!(options.period_ms, 400);
        assert_eq!(options.fps, vec![10.0, 20.0, 30.0, 50.0]);
        assert_eq!(
            options.modes,
            vec![
                ("deterministic_raw", vec!["raw"]),
                ("real_encoder_raw_flow", vec!["raw", "flow"]),
            ]
        );
        let options = parse(&[
            "--rounds",
            "3",
            "--lead-us",
            "0",
            "--delay-us",
            "5",
            "--window-ms",
            "0",
            "--period-ms",
            "10",
            "--fps",
            "5,2.5",
            "--modes",
            "raw+flow",
        ])
        .expect("overrides parse");
        assert_eq!(options.rounds, 3);
        assert_eq!(options.lead_us, 0);
        assert_eq!(options.delay_us, 5);
        assert_eq!(options.window_ms, 0);
        assert_eq!(options.period_ms, 10);
        assert_eq!(options.fps, vec![5.0, 2.5]);
        assert_eq!(
            options.modes,
            vec![("real_encoder_raw_flow", vec!["raw", "flow"])]
        );
    }

    #[test]
    fn rejects_missing_invalid_unknown_and_out_of_range_values() {
        for args in [
            vec!["--rounds"],
            vec!["--rounds", "x"],
            vec!["--rounds", "0"],
            vec!["--rounds", "4294967296"],
            vec!["--period-ms", "0"],
            vec!["--fps", "0"],
            vec!["--fps", "-1"],
            vec!["--fps", "NaN"],
            vec!["--fps", "inf"],
            vec!["--fps", ""],
            vec!["--modes", ""],
            vec!["--modes", "unknown"],
            vec!["--bogus"],
        ] {
            assert!(parse(&args).is_err(), "accepted {args:?}");
        }
    }
}
