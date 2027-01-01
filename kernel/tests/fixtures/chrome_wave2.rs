// Real Chrome wave2 observations for P10 E2 (new tests only; old chrome.rs cases untouched).
// Run via the release E2 script or:
//   HRT_TEST_HEADED=1 (headed) / unset (headless); HRT_W9_EVIDENCE_DIR=<evidence raw dir>
//   cargo test --release --locked --offline --all-features --test acceptance_strict chrome_wave2:: -- --ignored --nocapture --test-threads=1
use super::*;

fn assets() -> PathBuf {
    repo().join("kernel/tests/fixtures/chrome_wave2_assets")
}

fn mode() -> String {
    std::env::var("HRT_WAVE2_RUN_MODE").unwrap_or_else(|_| {
        if std::env::var_os("HRT_TEST_HEADED").is_some() { "headed-from-env".to_owned() } else { "headless-from-env".to_owned() }
    })
}

fn chrome_device(config: &mut Value, page: &str) {
    let assets = assets();
    config["device"]["adapter"] = json!(text(&assets.join("tee-adapter.mjs")));
    config["device"]["url"] = json!(text(&assets.join(page)));
    // The real adapter's default allow-root is its own `browser/` directory,
    // while this transparent wrapper serves the local wave2 assets elsewhere.
    // Keep the fixture explicit and fail closed at that asset root.
    config["device"]["allow_roots"] = json!([text(&assets)]);
    config["device"]["headless"] = json!(std::env::var_os("HRT_TEST_HEADED").is_none());
    if let Ok(channel) = std::env::var("HRT_TEST_CHANNEL") {
        if !channel.is_empty() {
            config["device"]["channel"] = json!(channel);
        }
    }
    if let Ok(viewport) = std::env::var("HRT_TEST_VIEWPORT") {
        if !viewport.is_empty() {
            config["device"]["viewport"] = json!(viewport);
        }
    }
    if let Ok(raw) = std::env::var("HRT_TEST_DEVICE_SCALE_FACTOR") {
        if !raw.is_empty() {
            let scale: f64 = raw.parse().expect("positive device scale factor");
            config["device"]["device_scale_factor"] = json!(scale);
        }
    }
    config["device"]["wake_poll_us"] = json!(500);
    config["device"]["idle_poll_us"] = json!(250);
    // Existing real-Chrome tests use this exact minimal file: test-only exception:
    // file URL and fixed-coordinate clicks on the local synthetic document. Other
    // production security rules remain enabled.
    config["security"]["policy"] = json!({"rules": {"url_scheme": "off", "unidentified_target": "off"}});
}

fn start_wave2(evidence: &Evidence, config: &Value, seconds: &str) -> Running {
    let path = write_config(evidence, config);
    let real_adapter = text(&repo().join("browser/adapter.mjs"));
    let log_path = text(&evidence.path("adapter/wire.jsonl"));
    let shots = text(&evidence.path("adapter/shots"));
    let run_mode = mode();
    let env: Vec<(&str, &str)> = vec![
        ("HRT_WAVE2_REAL_ADAPTER", real_adapter.as_str()),
        ("HRT_WAVE2_ADAPTER_LOG", log_path.as_str()),
        ("HRT_WAVE2_SHOTS_DIR", shots.as_str()),
        ("HRT_WAVE2_RUN_MODE", run_mode.as_str()),
        ("HRT_SELF_TEST_SECONDS", seconds),
    ];
    let host = Running::start(evidence, &path, &["--panel-port", "0", "--self-test"], &env);
    evidence.write_json("wave2-mode.json", &json!({"mode": run_mode, "hrt_test_headed_present": std::env::var_os("HRT_TEST_HEADED").is_some(), "headless_config": std::env::var_os("HRT_TEST_HEADED").is_none(), "self_test_seconds": seconds}));
    // Keep the host alive; caller waits on it.
    host
}

fn wire(evidence: &Evidence) -> Vec<Value> {
    let path = evidence.path("adapter/wire.jsonl");
    if !path.exists() { return Vec::new(); }
    read_jsonl(&path)
}

fn wire_from_adapter(w: &[Value]) -> Vec<&Value> {
    w.iter().filter(|e| e["dir"] == "from_adapter").map(|e| &e["msg"]).collect()
}
fn wire_to_adapter(w: &[Value]) -> Vec<&Value> {
    w.iter().filter(|e| e["dir"] == "to_adapter").map(|e| &e["msg"]).collect()
}
fn wire_console(w: &[Value]) -> Vec<String> {
    wire_from_adapter(w).into_iter().filter(|m| m["type"] == "event" && m["kind"] == "console").filter_map(|m| m["text"].as_str().map(str::to_owned)).collect()
}
fn wire_scenes(w: &[Value]) -> Vec<Value> {
    wire_from_adapter(w).into_iter().filter(|m| m["type"] == "event" && m["kind"] == "scene").map(|m| json!({"epoch": m["epoch"], "revision": m["revision"], "title": m["title"], "url": m["url"], "foreground": m["foreground"], "visible": m["visible"]})).collect()
}
fn wire_adapter_logs(w: &[Value]) -> Vec<String> {
    wire_from_adapter(w).into_iter().filter(|m| m["type"] == "log").filter_map(|m| m["msg"].as_str().map(str::to_owned)).collect()
}
fn wire_acts_sent(w: &[Value]) -> Vec<Value> {
    wire_to_adapter(w).into_iter().filter(|m| m["type"] == "act").cloned().collect()
}
fn wire_captures_sent(w: &[Value]) -> Vec<Value> {
    wire_to_adapter(w).into_iter().filter(|m| m["type"] == "capture").cloned().collect()
}
fn wire_capture_errors(w: &[Value]) -> Vec<Value> {
    wire_from_adapter(w).into_iter().filter(|m| m["type"] == "capture" && m.get("error").is_some()).map(|m| json!({"id": m["id"], "error": m["error"]})).collect()
}

fn user_content(req: &Value) -> Vec<Value> {
    req["body"]["input"].as_array().and_then(|items| items.iter().rev().find(|item| item["role"] == "user")).and_then(|item| item["content"].as_array()).cloned().unwrap_or_default()
}

fn view_images(req: &Value) -> Vec<(String, String)> {
    let content = user_content(req);
    let mut out = Vec::new();
    for (i, part) in content.iter().enumerate() {
        if let Some(url) = part["image_url"].as_str() {
            let mut notes = Vec::new();
            for next in &content[i + 1..] {
                match next["type"].as_str() {
                    Some("input_image") => break,
                    Some("input_text") | Some("text") => if let Some(t) = next["text"].as_str() { notes.push(t.to_owned()); },
                    _ => {}
                }
            }
            let note = notes.join("\n");
            if note.contains("kind=view") || note.contains("view observation") {
                out.push((url.to_owned(), note));
            }
        }
    }
    out
}

fn image_jpeg(url: &str) -> Vec<u8> {
    use base64::Engine as _;
    let raw = url.split_once(',').map(|p| p.1).expect("data URL comma");
    base64::engine::general_purpose::STANDARD.decode(raw).expect("base64 image")
}

fn image_rgb(url: &str, width: u32, height: u32, x: u32, y: u32) -> [u8; 3] {
    let rgba = hyperreactor_kernel::media::codec::decode_jpeg(&image_jpeg(url), width, height).expect("JPEG decodes at advertised size");
    pixel_rgb(&rgba, width, x, y)
}

fn pixel_rgb(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 3] {
    let i = 4 * (y as usize * width as usize + x as usize);
    [rgba[i], rgba[i + 1], rgba[i + 2]]
}

fn event_counts(events: &[Value]) -> Value {
    let mut m = serde_json::Map::new();
    for e in events {
        if let Some(kind) = e["kind"].as_str() {
            let n = m.get(kind).and_then(Value::as_u64).unwrap_or(0) + 1;
            m.insert(kind.to_owned(), json!(n));
        }
    }
    Value::Object(m)
}

#[test]
#[ignore = "requires the selected Chromium channel and locked npm dependencies"]
fn wave2_physical_edges_reach_only_the_intended_page_pixels() {
    let channel = std::env::var("HRT_TEST_CHANNEL")
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "chrome".to_owned());
    let mut passed = true;
    for (case, viewport, dpr, x, y) in [
        // 643 * .75 = 482.25: physical x=482 projects inside CSS but outside the raster.
        ("wave2_edges_subunit", "643x403", 0.75, 481, 301),
        ("wave2_edges_double", "640x400", 2.0, 1279, 799),
    ] {
        passed &= run_case(case, |evidence| {
            let page = evidence.write("edge.html", r#"<!doctype html><meta charset="utf-8"><title>Physical edges</title>
                <script>
                for (const kind of ["pointerdown", "pointerup"]) addEventListener(kind, e => {
                  if (e.isTrusted) console.log("edge:" + JSON.stringify([kind, e.clientX, e.clientY, devicePixelRatio]));
                });
                </script>"#);
            let mut script = tool_call(0, "drag", &json!({"from_x":x+1,"from_y":0,"to_x":0,"to_y":0}));
            script.extend(tool_call(1, "drag", &json!({"from_x":0,"from_y":0,"to_x":0,"to_y":y+1})));
            script.extend(tool_call(2, "drag", &json!({"from_x":x-24,"from_y":y-12,"to_x":x,"to_y":y})));
            script.extend(tool_call(3, "move", &json!({"x":24,"y":48})));
            script.push(completed_event());
            let mock = MockModel::start(evidence, vec![script]);
            // Start one period after registration so the page's initial DOM
            // mutation is observed before this round takes its scene snapshot.
            let trigger = llm_trigger(
                json!({"kind":"periodic","period_ms":500}), 1, "once",
                &["fire", "renew", "commit", "inference", "hid", "view"], basic_grants(),
                json!([{"kind":"text","text":"Drag on the local test surface."}]),
                &["drag", "move"], &["drag", "move"], json!({}),
            );
            let mut config = base_config(evidence, &mock, &evidence.path("unused.json"), vec![trigger], &["kernel"]);
            chrome_device(&mut config, &text(&std::path::absolute(page).unwrap()));
            config["device"]["headless"] = json!(true);
            config["device"]["viewport"] = json!(viewport);
            config["device"]["device_scale_factor"] = json!(dpr);
            let finished = start_wave2(evidence, &config, "2").wait(PATIENCE);
            assert_eq!(finished.code, 0, "{}", finished.stderr);
            let events = read_jsonl(&evidence.path("obs/events.jsonl"));
            assert_reconciled(evidence, &events);
            let rejected = events_of(&events, "effect.rejected");
            assert_eq!(rejected.len(), 2);
            assert!(rejected.iter().all(|e| {
                e["data"]["op"] == "drag" && e["data"]["ticket"].is_null()
                    && e["data"]["reason"] == "point outside the physical viewport"
            }), "unexpected refusal: {rejected:?}");
            assert_eq!(count_kind(&events, "effect.applied"), 2);
            let log = wire(evidence);
            let hello = wire_from_adapter(&log).into_iter().find(|m| m["type"] == "hello")
                .expect("browser adapter handshake");
            let engine = &hello["caps"]["engine"];
            assert_eq!(engine["channel"], channel);
            let product = engine["product"].as_str().unwrap_or_default();
            match channel.as_str() {
                "msedge" => assert!(product.starts_with("Edg/"), "{engine}"),
                "chrome" => assert!(product.starts_with("Chrome/"), "{engine}"),
                _ => {}
            }
            let acts = wire_acts_sent(&log);
            assert_eq!(acts.len(), 2, "only the valid drag and following move should reach the browser");
            assert_eq!(acts[0]["op"], "drag");
            assert_eq!(acts[1]["op"], "move");
            let css = |px| f64::from(px) / dpr;
            let check_point = |point: &Value, px, py| {
                assert!((point["x"].as_f64().unwrap() - css(px)).abs() < 1e-9);
                assert!((point["y"].as_f64().unwrap() - css(py)).abs() < 1e-9);
            };
            check_point(&acts[1]["at"], 24, 48);

            // Console events can follow the act receipt. Compare page order after shutdown.
            let points: Vec<Value> = wire_console(&log).iter()
                .filter_map(|s| s.strip_prefix("edge:").map(|p| serde_json::from_str(p).unwrap()))
                .collect();
            assert_eq!(points.len(), 2);
            for (i, kind, field, px, py) in [
                (0, "pointerdown", "from", x - 24, y - 12),
                (1, "pointerup", "at", x, y),
            ] {
                check_point(&acts[0][field], px, py);
                assert_eq!(points[i][0], kind);
                assert_eq!(points[i][3].as_f64(), Some(dpr));
                assert!((points[i][1].as_f64().unwrap() - css(px)).abs() < 0.001);
                assert!((points[i][2].as_f64().unwrap() - css(py)).abs() < 0.001);
            }
            let released = events_of(&events, "input.released");
            assert_eq!(released.len(), 1);
            assert_eq!(released[0]["data"]["purpose"], "shutdown");
            assert_eq!(released[0]["data"]["requested"]["all"], true);
            assert_eq!(events.last().unwrap()["kind"], "host.stopped");
        });
    }
    assert!(passed);
}

#[test]
#[ignore = "requires installed Chrome, locked npm dependencies and the transparent evidence tee"]
fn wave2_p07_real_chrome_static_then_local_change_wakes_model_click_changes_page() {
    let ok = run_case("wave2_p07_change_watch_real_chrome", |evidence| {
        let mut script = tool_call(0, "click", &json!({"x": 160, "y": 92}));
        script.push(completed_event());
        let scripts = vec![script, vec![text_event("change noted and clicked"), completed_event()]];
        let mock = MockModel::start(evidence, scripts);
        let source = json!({"kind": "frame_change", "frame_change": {"feed": 1, "settle_ms": 200, "max_wait_ms": 1200, "cooldown_ms": 250, "noise_filter": "standard"}});
        // Headed Chrome startup and the explicit startup-anchor round can make
        // the settled red frame older than the normal 1.5s action freshness
        // window. Keep this acceptance fixture bounded but generous enough to
        // measure the post-anchor pixel path instead of rejecting the click.
        let capture = json!({"feeds": [{"id": 1, "formats": ["raw"], "roi": {"x": 0, "y": 0, "w": 320, "h": 180}, "window": {"latest": {"count": 1, "max_age_ms": 10000}}}]});
        let blocks = json!([{"kind": "text", "text": "A static page must not wake the model. After the local page turns the target red, click the changed target at (160,92)."}, {"kind": "receipts", "source": "receipts"}]);
        let trigger = llm_trigger(
            source, 4, "auto",
            &["fire", "renew", "commit", "inference", "hid", "view", "capture"],
            basic_grants(), blocks, &["click"], &["click"], capture,
        );
        let mut config = base_config(evidence, &mock, &evidence.path("unused-control.json"), vec![trigger], &["kernel"]);
        chrome_device(&mut config, "wave2-change.html");
        let mut host = start_wave2(evidence, &config, "13");
        // Headed Chrome can take several seconds to start. Start the 3s static
        // window once the real watcher has actually sent its first local capture;
        // a slow browser startup must not be misreported as missing sampling.
        let started = Instant::now();
        let mut first_capture_wait_ms = None;
        while started.elapsed() < Duration::from_secs(15) {
            let w = wire(evidence);
            if !wire_captures_sent(&w).is_empty() {
                first_capture_wait_ms = Some(started.elapsed().as_millis() as u64);
                break;
            }
            if !host.is_running() { break; }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(first_capture_wait_ms.is_some(), "the candidate host/adapter never sent a local watcher capture request within 15s; host stderr: {}", host.stderr());
        let static_started = Instant::now();
        thread::sleep(Duration::from_millis(3100));
        let static_elapsed_ms = static_started.elapsed().as_millis() as u64;
        let requests_at_static = mock.requests().len();
        let wire_at_static = wire(evidence);
        let captures_at_static = wire_captures_sent(&wire_at_static).len();
        evidence.write_json("wave2-static-window.json", &json!({
            "first_capture_wait_ms": first_capture_wait_ms, "elapsed_ms": static_elapsed_ms,
            "mock_requests_at_static": requests_at_static,
            "capture_requests_sent_at_static": captures_at_static,
            "capture_errors_at_static": wire_capture_errors(&wire_at_static),
            "console_at_static": wire_console(&wire_at_static),
            "host_running": host.is_running(),
        }));
        assert!(static_elapsed_ms >= 3000, "static window must be at least 3s");
        assert!(captures_at_static >= 1, "local watcher sampling must have sent capture requests during the static window: {}", host.stderr());
        assert_eq!(requests_at_static, 0, "static page must not produce a model request");
        assert!(wire_acts_sent(&wire_at_static).is_empty(), "static page must not receive any device act");
        let finished = host.wait(PATIENCE);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let requests = mock.requests();
        let wire_all = wire(evidence);
        diagnostics(evidence, &finished, &events, &[], &requests);
        let console = wire_console(&wire_all);
        let scenes = wire_scenes(&wire_all);
        let captures = wire_captures_sent(&wire_all);
        let cap_errors = wire_capture_errors(&wire_all);
        let acts = wire_acts_sent(&wire_all);
        evidence.write_json("wave2-observations.json", &json!({
            "first_capture_wait_ms": first_capture_wait_ms, "static_elapsed_ms": static_elapsed_ms, "requests_at_static": requests_at_static,
            "capture_requests_sent": captures.len(), "capture_errors": cap_errors.len(),
            "cap_error_codes": cap_errors.iter().filter_map(|e| e["error"]["code"].as_str()).collect::<Vec<_>>(),
            "capture_first_requests": captures.iter().take(3).cloned().collect::<Vec<_>>(),
            "first_three_capture_errors": cap_errors.iter().take(3).cloned().collect::<Vec<_>>(),
            "acts_sent": acts.len(), "console": console, "scene_titles": scenes.iter().map(|s| s["title"].clone()).collect::<Vec<_>>(),
            "event_counts": event_counts(&events), "requests": requests.len(), "summary": finished.summary(),
        }));
        assert_eq!(finished.code, 0, "hr-host exits cleanly: {}", finished.stderr);
        assert_eq!(finished.summary()["drained"], true);
        let cap_codes: Vec<&str> = cap_errors.iter().filter_map(|e| e["error"]["code"].as_str()).collect();
        assert!(!requests.is_empty(), "a settled local red change must wake the model; watcher saw no change (capture errors={}, codes={:?}); events: {}", cap_errors.len(), cap_codes, event_counts(&events));
        assert!(console.iter().any(|s| s.contains("wave2-change auto-red")), "the local red change happened in real Chrome: {console:?}");
        assert!(count_kind(&events, "effect.applied") >= 1, "model clicked after the change: {}", event_counts(&events));
        assert!(console.iter().any(|s| s.contains("wave2-change trusted-click 1")), "the HRt click actually reached the page and changed it: {console:?}");
        assert_eq!(count_kind(&events, "round.aborted"), 0, "no aborted round: {}", event_counts(&events));
        assert_reconciled(evidence, &events);
    });
    assert!(ok, "wave2 P07 real Chrome change-watch case failed");
}

fn latest_request_image(req: &Value) -> Option<String> {
    user_content(req).iter().find_map(|part| part["image_url"].as_str().map(str::to_owned))
}

#[test]
#[ignore = "requires installed Chrome, locked npm dependencies and the transparent evidence tee"]
fn wave2_p07_real_chrome_pixel_only_canvas_settles_without_title_or_dom_signal_and_click_repaints() {
    let ok = run_case("wave2_p07_pixel_only_no_dom_real_chrome", |evidence| {
        // Consume the deliberate startup-anchor round before measuring the
        // static blue window. This keeps startup anchoring separate from
        // settled pixel wakes.
        let startup = vec![completed_event()];
        let mut click = tool_call(0, "click", &json!({"x": 160, "y": 92}));
        click.push(completed_event());
        let scripts = vec![
            startup,
            click,
            vec![text_event("pixel-only green frame observed after click"), completed_event()],
        ];
        let mock = MockModel::start(evidence, scripts);
        let source = json!({"kind": "frame_change", "frame_change": {"feed": 1, "settle_ms": 200, "max_wait_ms": 1200, "cooldown_ms": 250, "noise_filter": "standard"}});
        let capture = json!({"feeds": [{"id": 1, "formats": ["raw"], "roi": {"x": 0, "y": 0, "w": 320, "h": 180}, "window": {"latest": {"count": 1, "max_age_ms": 10000}}}]});
        let blocks = json!([{"kind": "text", "text": "Only canvas pixels change; title, URL, text and DOM stay identical. When the changed frame arrives, click the canvas at (160,92)."}, {"kind": "receipts", "source": "receipts"}]);
        let mut trigger = llm_trigger(
            source, 4, "auto",
            &["fire", "renew", "commit", "inference", "hid", "view", "capture"],
            basic_grants(), blocks, &["click"], &["click"], capture,
        );
        // This headed fixture deliberately consumes a startup anchor before the
        // settled pixel changes. Give the test action a bounded validity window
        // that covers that explicit startup phase without making it unbounded.
        trigger["validity"] = json!({"max_age_ms": 10_000});
        let mut config = base_config(evidence, &mock, &evidence.path("unused-control.json"), vec![trigger], &["kernel"]);
        chrome_device(&mut config, "wave2-pixel-only.html");
        let mut host = start_wave2(evidence, &config, "15");
        // Wait for real local sampling, then keep a static window while the
        // canvas is still blue. Headed startup is slow; startup is not reported
        // as missing sampling.
        let started = Instant::now();
        let mut first_capture_wait_ms = None;
        while started.elapsed() < Duration::from_secs(15) {
            let w = wire(evidence);
            if !wire_captures_sent(&w).is_empty() {
                first_capture_wait_ms = Some(started.elapsed().as_millis() as u64);
                break;
            }
            if !host.is_running() { break; }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(first_capture_wait_ms.is_some(), "the candidate host/adapter never sent a pixel-watch capture request within 15s; host stderr: {}", host.stderr());
        let anchor_requests = mock.wait_requests(1, Duration::from_secs(5));
        assert_eq!(
            anchor_requests.len(),
            1,
            "the startup anchor must be the first model request"
        );
        let anchor_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let events = read_jsonl(&evidence.path("obs/events.jsonl"));
            if count_kind(&events, "round.finished") >= 1 {
                break;
            }
            assert!(
                Instant::now() < anchor_deadline,
                "the startup anchor round did not finish: {}",
                event_counts(&events)
            );
            thread::sleep(Duration::from_millis(25));
        }
        let static_started = Instant::now();
        thread::sleep(Duration::from_millis(3000));
        let static_elapsed_ms = static_started.elapsed().as_millis() as u64;
        let requests_at_static = mock.requests().len();
        let wire_at_static = wire(evidence);
        let captures_at_static = wire_captures_sent(&wire_at_static).len();
        let console_at_static = wire_console(&wire_at_static);
        evidence.write_json("wave2-pixel-only-static-window.json", &json!({
            "first_capture_wait_ms": first_capture_wait_ms, "elapsed_ms": static_elapsed_ms,
            "mock_requests_at_static": requests_at_static,
            "capture_requests_sent_at_static": captures_at_static,
            "capture_errors_at_static": wire_capture_errors(&wire_at_static),
            "console_at_static": console_at_static,
            "host_running": host.is_running(),
        }));
        assert!(static_elapsed_ms >= 3000, "static pixel window must be at least 3s");
        assert!(captures_at_static >= 1, "local watcher sampling happened while the canvas was static-blue: {}", host.stderr());
        assert_eq!(
            requests_at_static, 1,
            "static blue pixels must not add a model request after the startup anchor"
        );
        assert!(wire_acts_sent(&wire_at_static).is_empty(), "static page must not receive any device act");
        assert!(console_at_static.iter().any(|s| s.contains("wave2-pixel-only loaded static-blue")), "real Chrome loaded the pure-canvas fixture: {console_at_static:?}");

        let finished = host.wait(PATIENCE);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let requests = mock.requests();
        let wire_all = wire(evidence);
        diagnostics(evidence, &finished, &events, &[], &requests);
        let console = wire_console(&wire_all);
        let scenes = wire_scenes(&wire_all);
        let captures = wire_captures_sent(&wire_all);
        let cap_errors = wire_capture_errors(&wire_all);
        let acts = wire_acts_sent(&wire_all);
        let changes: Vec<Value> = events.iter().filter(|e| e["kind"] == "frame.change").cloned().collect();
        let settled_changes: Vec<Value> = changes
            .iter()
            .filter(|e| e["data"]["reason"] == "settled")
            .cloned()
            .collect();
        let change_requests: Vec<Value> = events.iter().filter(|e| e["kind"] == "change.requested").cloned().collect();
        let first_epoch = change_requests.first().map(|e| e["data"]["epoch"].clone());
        let first_revision = change_requests.first().map(|e| e["data"]["revision"].clone());
        let request_images: Vec<Value> = requests.iter().map(|req| json!({
            "image": latest_request_image(req),
            "user_content": user_content(req),
        })).collect();
        // Host self-test revocation sends release/bye at shutdown. A watcher
        // capture already in flight can then reject because the adapter closed
        // its page. That trailing transport error is not a pixel-detection
        // error: allow at most that single post-bye closed-page reply, while
        // requiring zero capture errors during the static window and before bye.
        let adapter_bye_wall_ms = wire_all.iter()
            .filter(|e| e["dir"] == "to_adapter" && e["msg"]["type"] == "bye")
            .filter_map(|e| e["wall_ms"].as_u64())
            .max();
        let mut shutdown_closed_captures = 0u32;
        let mut unexpected_capture_errors: Vec<Value> = Vec::new();
        for e in wire_all.iter().filter(|e| e["dir"] == "from_adapter" && e["msg"]["type"] == "capture" && e["msg"].get("error").is_some()) {
            let after_bye = adapter_bye_wall_ms.is_some_and(|bye| e["wall_ms"].as_u64().is_some_and(|wall| wall >= bye));
            let code = e["msg"]["error"]["code"].as_str().unwrap_or("");
            let message = e["msg"]["error"]["message"].as_str().unwrap_or("");
            let benign_shutdown = code == "capture_failed" && message.contains("Target page, context or browser has been closed") && after_bye;
            if benign_shutdown {
                shutdown_closed_captures += 1;
            } else {
                unexpected_capture_errors.push(json!({"wall_ms": e["wall_ms"], "id": e["msg"]["id"], "error": e["msg"]["error"]}));
            }
        }
        evidence.write_json("wave2-pixel-only-observations.json", &json!({
            "first_capture_wait_ms": first_capture_wait_ms, "static_elapsed_ms": static_elapsed_ms,
            "requests_at_static": requests_at_static, "capture_requests_sent": captures.len(),
            "capture_errors": cap_errors, "adapter_bye_wall_ms": adapter_bye_wall_ms,
            "shutdown_closed_captures": shutdown_closed_captures, "unexpected_capture_errors": unexpected_capture_errors,
            "acts_sent": acts, "console": console,
            "scenes": scenes, "changes": changes, "event_counts": event_counts(&events),
            "requests": requests.len(), "request_images": request_images, "summary": finished.summary(),
        }));
        assert_eq!(finished.code, 0, "hr-host exits cleanly: {}", finished.stderr);
        assert_eq!(finished.summary()["drained"], true);
        assert!(wire_capture_errors(&wire_at_static).is_empty(), "no capture errors during the static pixel window: {:?}", wire_capture_errors(&wire_at_static));
        assert!(unexpected_capture_errors.is_empty(), "capture replies must succeed except at most one in-flight page-closed reply trailing the host's adapter bye: unexpected={unexpected_capture_errors:?} all={cap_errors:?}");
        assert!(shutdown_closed_captures <= 1, "at most one in-flight watcher capture can trail shutdown: {shutdown_closed_captures}; raw={cap_errors:?}");
        assert_eq!(count_kind(&events, "round.aborted"), 0, "no aborted round: {}", event_counts(&events));
        assert_eq!(count_kind(&events, "change.frame_rejected"), 0, "no rejected watcher frame: {}", event_counts(&events));
        assert_eq!(count_kind(&events, "effect.applied"), 1, "the model click was applied: {}", event_counts(&events));
        assert!(console.iter().any(|s| s.contains("wave2-pixel-only auto-red dom-mutations 0")),
            "the visible red change came only from CanvasRenderingContext2D paints with zero DOM mutations: {console:?}");
        assert!(console.iter().any(|s| s.contains("wave2-pixel-only trusted-click 1 dom-mutations 0")),
            "the trusted HRt click reached the canvas listener and painted green with zero DOM mutations: {console:?}");
        assert!(console.iter().all(|s| !s.contains("ignored synthetic click")), "no synthetic click was used: {console:?}");

        // Adapter scene identity stayed byte-for-byte stable: no title event, no
        // DOM mutation revision, no new epoch. Only local capture pixels changed.
        assert!(!scenes.is_empty(), "the adapter announced the initial scene");
        assert!(scenes.iter().all(|s| s["title"] == "wave2-pixel-only-blue"), "title never changed in the real adapter: {scenes:?}");
        assert!(first_epoch.is_some() && first_revision.is_some(), "change requests were issued");
        assert!(change_requests.iter().all(|e| e["data"]["epoch"] == *first_epoch.as_ref().unwrap() && e["data"]["revision"] == *first_revision.as_ref().unwrap()),
            "every local sample stayed on one adapter epoch/revision; no title or DOM signal: {:?}", change_requests.iter().take(3).collect::<Vec<_>>());
        assert!(changes.iter().all(|e| e["data"]["epoch"] == *first_epoch.as_ref().unwrap()), "every frame.change belongs to that same stable scene: {changes:?}");
        assert_eq!(
            settled_changes.len(),
            3,
            "the startup baseline, red canvas change, and green click repaint each settle exactly once: {changes:?} events: {}",
            event_counts(&events)
        );
        assert_eq!(
            changes.len(),
            3,
            "one startup baseline plus two settled pixel changes: {changes:?}"
        );
        let alg = hyperreactor_kernel::change::ALGORITHM_NAME;
        let ver = hyperreactor_kernel::change::ALGORITHM_VERSION;
        for (i, change) in settled_changes.iter().enumerate() {
            let d = &change["data"];
            assert_eq!(d["reason"], "settled", "change {i} must be detector-settled, not anchor/epoch/anchor_fallback: {change}");
            assert_eq!(d["settled"], true, "change {i} settled=true: {change}");
            assert_eq!(d["forced"], false, "change {i} forced=false: {change}");
            assert_eq!(d["anchor_fallback"], Value::Null, "change {i} is not an anchor fallback: {change}");
            assert_eq!(d["algorithm"], alg, "algorithm identity: {change}");
            assert_eq!(d["algorithm_version"], ver, "algorithm version: {change}");
            assert!(d["bboxes"].as_array().is_some_and(|b| !b.is_empty()), "changed-canvas pixels yielded non-empty boxes: {change}");
            assert!(d["captured_us"].as_u64().is_some_and(|us| us > 0), "settled frame has real capture timestamp: {change}");
        }
        assert_ne!(
            settled_changes[0]["data"]["frame_seq"], settled_changes[1]["data"]["frame_seq"],
            "the green repaint is a new frame sequence"
        );
        assert!(
            settled_changes[1]["data"]["captured_us"].as_u64()
                > settled_changes[0]["data"]["captured_us"].as_u64(),
            "the click repaint settled later than the red change"
        );

        // Request zero is the startup anchor. Requests one and two correspond
        // to the two settled pure-pixel frames.
        assert_eq!(
            requests.len(),
            3,
            "one startup anchor plus two settled pure-pixel changes; counts={}",
            event_counts(&events)
        );
        assert_eq!(
            requests_at_static, 1,
            "still one startup request before the canvas changed"
        );
        assert_eq!(
            count_kind(&events, "round.started"),
            3,
            "one anchor round plus two settled rounds: {}",
            event_counts(&events)
        );
        let settled_request_images = &request_images[1..];
        let r0 = image_rgb(
            settled_request_images[0]["image"]
                .as_str()
                .expect("first settled request carries latest raw frame image"),
            320,
            180,
            160,
            90,
        );
        let r1 = image_rgb(
            settled_request_images[1]["image"]
                .as_str()
                .expect("second settled request carries latest raw frame image"),
            320,
            180,
            160,
            90,
        );
        assert!(r0[0] > 170 && r0[1] < 100 && r0[2] < 100, "first model round sees the new red canvas frame at its centre (JPEG q100 decode RGB={r0:?})");
        assert!(r1[1] > 110 && r1[0] < 100 && r1[2] < 130, "second model round sees the green canvas repaint from the HRt click (RGB={r1:?})");
        for (i, change) in settled_changes.iter().skip(1).enumerate() {
            let note = serde_json::to_string(&settled_request_images[i]["user_content"])
                .expect("request content serializes");
            let seq = change["data"]["frame_seq"].as_u64().expect("frame seq");
            let cap = change["data"]["captured_us"].as_u64().expect("capture timestamp");
            let marker = format!("latest frame seq={seq} captured_us={cap}");
            assert!(note.contains(&marker), "model request {i} annotation names the exact emitted frame ({marker}): {note}");
        }
        assert_reconciled(evidence, &events);
    });
    assert!(ok, "wave2 P07 pure-pixel no-DOM real Chrome change-watch case failed");
}

// Page A and B place the same rectangle in CSS pixels. Both the view
// request and click use physical pixels, including in a native viewport.
#[derive(Clone, Copy, Debug)]
struct VisionGrid(f64);

impl VisionGrid {
    fn page_a(log: &Path) -> Self {
        // A concurrent append can leave the last record incomplete. The
        // final wire() pass still checks every record strictly.
        let raw = fs::read(log).expect("scene log before first vision request");
        Self::from_wire(&raw).expect("page A reported a device scale")
    }

    fn from_wire(raw: &[u8]) -> Option<Self> {
        raw.rsplit(|b| *b == b'\n').filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .find(|e| e["dir"] == "from_adapter" && e["msg"]["kind"] == "scene"
                && e["msg"]["title"] == "wave2-vision-A")
            .and_then(|e| e["msg"]["viewport"]["dpr"].as_f64())
            .filter(|dpr| dpr.is_finite() && *dpr > 0.0)
            .map(Self)
    }

    fn px(self, css: u32) -> u32 {
        (f64::from(css) * self.0).round() as u32
    }

    fn view(self) -> Value {
        json!({"mode": "roi", "roi": {"x": self.px(40), "y": self.px(30), "w": self.px(80), "h": self.px(48)},
            "window": {"kind": "latest", "count": 1, "max_age_ms": 1500}})
    }

    fn next(self) -> Value {
        json!({"x": self.px(170), "y": self.px(148)})
    }

    // A fractional clip can gain a column or row to cover its far edge.
    // Compare the two snapped edges, keeping aligned clips exact.
    fn covers(self, origin: u32, span: u32, pixels: u32) -> bool {
        let near = self.px(origin);
        let far = self.px(origin + span);
        let aligned = [origin, origin + span].into_iter().all(|css| {
            (f64::from(css) * self.0 - f64::from(self.px(css))).abs() < 1e-6
        });
        pixels.abs_diff(far - near) <= u32::from(!aligned)
    }

    fn center(self, url: &str) -> [u8; 3] {
        use hyperreactor_kernel::media::codec::{CodecError, decode_jpeg};
        let jpeg = image_jpeg(url);
        let (w, h) = (self.px(80), self.px(48));
        let (rgba, w, h) = match decode_jpeg(&jpeg, w, h) {
            Ok(rgba) => (rgba, w, h),
            Err(CodecError::Dimensions { decoded: (w, h), .. })
                if self.covers(40, 80, w) && self.covers(30, 48, h) =>
                (decode_jpeg(&jpeg, w, h).expect("JPEG decodes at snapped size"), w, h),
            Err(error) => panic!("invalid vision ROI at {self:?}: {error:?}"),
        };
        pixel_rgb(&rgba, w, w / 2, h / 2)
    }
}

#[test]
fn vision_grid_uses_the_scene_and_bounds_fractional_clip_rounding() {
    let log = br#"{"dir":"from_adapter","msg":{"kind":"scene","title":"wave2-vision-A","viewport":{"dpr":1.08}}}
{"dir":"from_adapter","msg":{"kind":"scene","title":"wave2-vision-B","viewport":{"dpr":2}}}
{"dir":"from_"#;
    let page = VisionGrid::from_wire(log).unwrap();
    assert_eq!(page.view()["roi"], json!({"x":43, "y":32, "w":86, "h":52}));
    assert_eq!(page.next(), json!({"x":184, "y":160}));
    assert!(page.covers(40, 80, 87));
    assert!(VisionGrid(1.33).covers(40, 80, 108));
    assert!(!page.covers(40, 80, 89));
    assert!(!VisionGrid(1.0).covers(40, 80, 81));
    assert!(VisionGrid::from_wire(b"").is_none());
    let invalid = br#"{"dir":"from_adapter","msg":{"kind":"scene","title":"wave2-vision-A","viewport":{"dpr":0}}}"#;
    assert!(VisionGrid::from_wire(invalid).is_none());
}

fn vision_model(evidence: &Evidence, gate: &Path, navigated: Option<&Path>) -> (MockModel, Arc<std::sync::OnceLock<VisionGrid>>) {
    let grid = Arc::new(std::sync::OnceLock::new());
    let observed = grid.clone();
    let log = evidence.path("adapter/wire.jsonl");
    let gate = gate.to_path_buf();
    let navigated = navigated.map(Path::to_path_buf);
    let mock = MockModel::start_lazy(evidence, move || {
        let page = VisionGrid::page_a(&log);
        observed.set(page).unwrap();
        let view = |index| {
            let mut events = tool_call(index, "view", &page.view());
            events.push(completed_event());
            events
        };
        let mut click = tool_call(1, "click", &page.next());
        click[0] = click[0].clone().before(&gate);
        if let Some(navigated) = navigated {
            // The click streams immediately after the red view. Do not end
            // that turn on acknowledgement alone: navigation is asynchronous.
            click.push(completed_event().before(&navigated));
            vec![view(0), click, view(2), vec![text_event("second page observed"), completed_event()]]
        } else {
            click.push(completed_event());
            vec![view(0), click]
        }
    });
    (mock, grid)
}

fn active_vision_trigger(rounds: u32, commit_base_image: bool) -> Value {
    // A standing capture commits a page-A image older than the next view
    // window. Only the stale-history case should send it back to the model.
    let capture = if commit_base_image {
        json!({"feeds": [{"id": 1, "formats": ["raw"], "roi": {"x": 0, "y": 0, "w": 320, "h": 180}, "window": {"preroll_ms": 1000, "fps": 1}}]})
    } else {
        json!({"feeds": []})
    };
    let blocks = json!([{"kind": "text", "text": "Use view to observe the red ROI, then click Next page and observe the green ROI on the new page."}]);
    let mut trigger = llm_trigger(
        json!({"kind": "periodic", "period_ms": 2500}), rounds, "auto",
        &["fire", "renew", "commit", "inference", "hid", "view"], basic_grants(),
        blocks, &["click"], &["click"], capture,
    );
    // Never arm the second view against the outgoing page.
    trigger["schedule"]["max_inflight"] = json!(1);
    trigger["view"] = json!({"enabled": true, "modes": ["roi"], "max_ttl_ms": 4000, "max_ttl_turns": 1, "max_pure_rounds": 2});
    trigger
}

fn request_image_count(req: &Value) -> usize {
    req["body"]["input"].as_array().unwrap().iter()
        .filter_map(|item| item["content"].as_array()).flatten()
        .filter(|part| part["type"] == "input_image").count()
}

#[test]
#[ignore = "requires installed Chrome, locked npm dependencies and the transparent evidence tee"]
fn wave2_active_vision_observes_real_page_and_a_new_epoch_after_real_navigation() {
    let ok = run_case("wave2_active_vision_real_chrome_epoch", |evidence| {
        let navigated = evidence.path("page-b.gate");
        let slow_click = std::env::var_os("HRT_TEST_SLOW_VISION_CLICK").is_some();
        let (mock, grid) = vision_model(evidence, &evidence.path("red-view.gate"), Some(&navigated));
        let trigger = active_vision_trigger(4, false);
        let mut config = base_config(evidence, &mock, &evidence.path("unused-control.json"), vec![trigger], &["kernel"]);
        chrome_device(&mut config, "wave2-vision-a.html");
        // Four 2.5 s periods plus room for one skipped instant under load.
        let mut host = start_wave2(evidence, &config, "15");
        let first = mock.wait_requests(2, PATIENCE);
        assert_eq!(first.len(), 2, "expected the click round: {}", host.stderr());
        let views = view_images(&first[1]);
        assert!(!views.is_empty(), "cannot issue Next without the page A view");
        let page = *grid.get().expect("the first request observed page A");
        let red = page.center(&views[0].0);
        assert!(red[0] > 150 && red[1] < 110 && red[2] < 110, "expected red before Next: {red:?}");
        evidence.write("red-view.gate", "observed");
        let deadline = Instant::now() + Duration::from_secs(5);
        while host.is_running() && Instant::now() < deadline {
            // The live tee may be in the middle of appending its last line.
            // The final wire() below still parses every record strictly.
            let log = fs::read_to_string(evidence.path("adapter/wire.jsonl")).unwrap_or_default();
            if log.lines().rev().filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|e| e["dir"] == "from_adapter" && e["msg"]["kind"] == "scene"
                    && e["msg"]["title"] == "wave2-vision-B")
            {
                if slow_click {
                    // The click must start while the ROI is fresh. Hold the
                    // completion across the next 2.5 s instant instead. The
                    // delayed-action case below checks a late click is denied.
                    thread::sleep(Duration::from_millis(2_700));
                    assert_eq!(mock.requests().len(), 2, "the click round is still pending");
                }
                evidence.write("page-b.gate", if slow_click { "held 2700 ms" } else { "observed" });
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(navigated.exists(), "the adapter never observed page B: {}", host.stderr());
        let finished = host.wait(PATIENCE);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let requests = mock.requests();
        let wire_all = wire(evidence);
        diagnostics(evidence, &finished, &events, &[], &requests);
        let mut request_summaries = Vec::new();
        for (i, req) in requests.iter().enumerate() {
            let views = view_images(req);
            let mut decoded = Vec::new();
            for (url, note) in &views {
                decoded.push(json!({"rgb_center": page.center(url), "note": note, "url_prefix": url.chars().take(64).collect::<String>()}));
            }
            request_summaries.push(json!({"index": i, "has_view_tool": req["body"]["tools"].as_array().is_some_and(|t| t.iter().any(|tool| tool["name"] == "view")), "view_images": decoded, "content_text": serde_json::to_string(&user_content(req)).unwrap_or_default().chars().take(800).collect::<String>()}));
        }
        let scenes = wire_scenes(&wire_all);
        let console = wire_console(&wire_all);
        let acts = wire_acts_sent(&wire_all);
        let shots = wire_all.iter().filter(|e| e["dir"] == "shot").cloned().collect::<Vec<_>>();
        evidence.write_json("wave2-observations.json", &json!({
            "summary": finished.summary(), "requests": requests.len(), "request_summaries": request_summaries,
            "wire_scenes": scenes, "console": console, "acts_sent": acts.len(), "raw_shots": shots,
            "capture_errors": wire_capture_errors(&wire_all), "event_counts": event_counts(&events),
        }));
        assert_eq!(finished.code, 0, "hr-host exits cleanly: {}", finished.stderr);
        assert_eq!(finished.summary()["drained"], true);
        assert_eq!(requests.len(), 4, "four periodic rounds (view, click, view, done): {}", event_counts(&events));
        assert_eq!(requests.iter().map(request_image_count).collect::<Vec<_>>(), [0, 1, 0, 1],
            "ephemeral views never re-enter the next request through history");
        let starts = events_of(&events, "round.started");
        let finishes = events_of(&events, "round.finished");
        assert_eq!((starts.len(), finishes.len()), (4, 4));
        for i in 1..4 {
            assert!(finishes[i - 1]["seq"].as_u64().unwrap() < starts[i]["seq"].as_u64().unwrap(),
                "dependent vision rounds must not overlap");
        }
        assert!(requests[0]["body"]["tools"].as_array().is_some_and(|t| t.iter().any(|tool| tool["name"] == "view")), "round 1 offers the view core tool: {}", request_summaries[0]);
        let v2 = view_images(&requests[1]);
        assert!(!v2.is_empty(), "round 2 receives the armed ROI view observation; tools/results: {}", request_summaries[1]["content_text"]);
        assert!(v2[0].1.contains("ephemeral=true") && v2[0].1.contains("kind=view") && v2[0].1.contains("mode=roi"), "round 2 view note: {}", v2[0].1);
        let rgb_a = page.center(&v2[0].0);
        assert!(rgb_a[0] > 150 && rgb_a[1] < 110 && rgb_a[2] < 110, "the active view of page A shows its red ROI pixels: {rgb_a:?}");
        let v4 = view_images(&requests[3]);
        assert!(!v4.is_empty(), "round 4 receives a view observation after real navigation: {}", request_summaries[3]["content_text"]);
        assert!(v4[0].1.contains("ephemeral=true") && v4[0].1.contains("kind=view") && v4[0].1.contains("mode=roi"), "round 4 view note: {}", v4[0].1);
        let rgb_b = page.center(&v4[0].0);
        assert!(rgb_b[1] > 140 && rgb_b[0] < 100 && rgb_b[2] < 130, "the active view after navigation shows page B green ROI pixels: {rgb_b:?}");
        assert_ne!(v2[0].0, v4[0].0, "the post-navigation view is a new image, not the old red view");
        let scene_a = scenes.iter().find(|s| s["title"].as_str().is_some_and(|t| t.contains("wave2-vision-A"))).cloned().expect("adapter scene event for page A");
        let scene_b = scenes.iter().find(|s| s["title"].as_str().is_some_and(|t| t.contains("wave2-vision-B"))).cloned().expect("adapter scene event for page B after navigation");
        assert!(scene_b["epoch"].as_u64().unwrap_or(0) > scene_a["epoch"].as_u64().unwrap_or(0), "real navigation advances the adapter epoch: A={scene_a} B={scene_b}");
        assert!(console.iter().any(|s| s.contains("wave2-vision-a next-clicked")) && console.iter().any(|s| s.contains("wave2-vision-b loaded green")), "real Chrome navigated to page B: {console:?}");
        assert_eq!(acts.len(), 1, "one real click act was sent to the adapter: {acts:?}");
        for (axis, css) in [("x", 170.0), ("y", 148.0)] {
            let sent = acts[0]["at"][axis].as_f64().expect("CSS click coordinate");
            assert!(((sent - css) * page.0).abs() <= 0.5 + 1e-6, "Next {axis}: {sent}");
        }
        assert_eq!(count_kind(&events, "effect.applied"), 1, "click effect applied: {}", event_counts(&events));
        let timelines = events_of(&events, "round.timeline");
        let dispatched = events_of(&events, "effect.dispatched");
        assert_eq!((timelines.len(), dispatched.len()), (4, 1));
        let click = &timelines[1]["data"];
        assert_eq!(dispatched[0]["round"], timelines[1]["round"]);
        let sent = dispatched[0]["at_us"].as_u64().unwrap();
        assert_eq!(click["stale_actions"], 0);
        let observed = click["evidence_us"].as_u64().unwrap();
        assert_eq!(click["action_deadline_us"], observed + 1_500_000);
        assert!((observed..observed + 1_500_000).contains(&sent), "clicked while evidence was fresh");
        assert_eq!(count_kind(&events, "round.aborted"), 0, "no aborted round: {}", event_counts(&events));
        assert!(!shots.is_empty(), "tee saved raw capture frames from the real Chrome adapter: {shots:?}");
        assert_reconciled(evidence, &events);
    });
    assert!(ok, "wave2 active-vision real Chrome case failed");
}

fn stale_vision_case(name: &str, history: bool) {
    let ok = run_case(name, |evidence| {
        let release = evidence.path("release-click.gate");
        let (mock, grid) = vision_model(evidence, &release, None);
        let trigger = active_vision_trigger(2, history);
        let mut config = base_config(evidence, &mock, &evidence.path("unused-control.json"), vec![trigger], &["kernel"]);
        chrome_device(&mut config, "wave2-vision-a.html");
        let mut host = start_wave2(evidence, &config, if history { "8" } else { "11" });
        let requests = mock.wait_requests(2, PATIENCE);
        assert_eq!(requests.len(), 2);
        let views = view_images(&requests[1]);
        assert_eq!(views.len(), 1, "the request includes a real view");
        let red = grid.get().expect("the first request observed page A").center(&views[0].0);
        assert!(red[0] > 150 && red[1] < 110 && red[2] < 110, "page A ROI: {red:?}");
        if history {
            assert_eq!(request_image_count(&requests[0]), 1);
            assert_eq!(request_image_count(&requests[1]), 2);
            let old = latest_request_image(&requests[0]).expect("committed page-A observation");
            assert!(requests[1]["body"]["input"][0]["content"].as_array().unwrap().iter()
                .any(|part| part["image_url"].as_str() == Some(old.as_str())),
                "the old observation was actually replayed in the prompt");
        } else {
            assert_eq!(request_image_count(&requests[0]), 0);
            assert_eq!(request_image_count(&requests[1]), 1);
            thread::sleep(Duration::from_millis(2_700));
            assert_eq!(mock.requests().len(), 2, "the click did not complete at the next tick");
        }
        evidence.write("release-click.gate", "release");
        let finished = host.wait(PATIENCE);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let wire_all = wire(evidence);
        diagnostics(evidence, &finished, &events, &[], &mock.requests());
        assert_eq!(finished.code, 0);
        assert_eq!(finished.summary()["drained"], true);
        assert_eq!(mock.requests().len(), 2);
        assert_eq!(count_kind(&events, "round.finished"), 2);
        assert_eq!(count_kind(&events, "round.aborted"), 0);
        let queued = events_of(&events, "effect.queued");
        let rejected = events_of(&events, "effect.rejected");
        assert_eq!((queued.len(), rejected.len()), (1, 1));
        assert_eq!(queued[0]["data"]["op"], "click");
        assert!(rejected[0]["data"]["reason"].as_str().unwrap().contains("stale"));
        let timelines = events_of(&events, "round.timeline");
        assert_eq!(timelines.len(), 2);
        assert_eq!(queued[0]["round"], timelines[1]["round"]);
        let click = &timelines[1]["data"];
        assert_eq!(click["stale_actions"], 1);
        let observed = click["evidence_us"].as_u64().unwrap();
        let deadline = click["action_deadline_us"].as_u64().unwrap();
        assert_eq!(deadline, observed + 1_500_000);
        if history {
            assert_eq!(timelines[0]["data"]["evidence_us"], observed);
            assert!(deadline < click["opportunity_us"].as_u64().unwrap());
        } else {
            let sent = click["sent_us"].as_u64().unwrap();
            assert!((observed..deadline).contains(&sent), "the delayed call started with a fresh view");
            assert!(click["first_byte_us"].as_u64().unwrap() >= deadline, "only the reply was late");
        }
        assert!(queued[0]["at_us"].as_u64().unwrap() >= deadline);
        assert_eq!(count_kind(&events, "effect.dispatched"), 0);
        assert_eq!(count_kind(&events, "effect.applied"), 0);
        assert!(wire_acts_sent(&wire_all).is_empty());
        assert!(!wire_scenes(&wire_all).iter().any(|scene| scene["title"] == "wave2-vision-B"));
        assert_reconciled(evidence, &events);
    });
    assert!(ok, "{name} failed");
}

#[test]
#[ignore = "requires installed Chrome, locked npm dependencies and the transparent evidence tee"]
fn wave2_active_vision_rejects_a_click_based_on_old_history_in_real_chrome() {
    stale_vision_case("wave2_active_vision_stale_history", true);
}

#[test]
#[ignore = "requires installed Chrome, locked npm dependencies and the transparent evidence tee"]
fn wave2_active_vision_rejects_a_delayed_click_in_real_chrome() {
    stale_vision_case("wave2_active_vision_stale_click", false);
}

#[test]
#[ignore = "requires installed Chrome, locked npm dependencies and the transparent evidence tee"]
fn wave2_p03_estop_releases_a_really_held_key_in_real_chrome_and_stops() {
    let ok = run_case("wave2_p03_estop_held_key_real_chrome", |evidence| {
        let mut script = tool_call(0, "hold_key", &json!({"key": "a"}));
        // Keep the model stream open so the round (and the held key) stays live until Estop.
        script.push(MockEvent { before: None, sse: None, close: false, hold: true });
        let mock = MockModel::start(evidence, vec![script]);
        let blocks = json!([{"kind": "text", "text": "Hold the a key with hold_key and keep it held."}]);
        let trigger = llm_trigger(
            json!({"kind": "once", "at_ms": 0}), 1, "once",
            &["fire", "renew", "commit", "inference", "hid", "view"], basic_grants(),
            blocks, &["hold_key"], &["hold_key"], json!({"feeds": []}),
        );
        let mut config = base_config(evidence, &mock, &evidence.path("unused-control.json"), vec![trigger], &["kernel"]);
        chrome_device(&mut config, "wave2-estop.html");
        let mut host = start_wave2(evidence, &config, "12");
        let url = host.panel_url();
        let deadline = Instant::now() + Duration::from_secs(9);
        let mut before_wire = Vec::new();
        let mut held_console_seen = false;
        while Instant::now() < deadline {
            let w = wire(evidence);
            let console = wire_console(&w);
            let scenes = wire_scenes(&w);
            if !wire_acts_sent(&w).is_empty() && (console.iter().any(|s| s.contains("wave2-key keydown a held=true")) || scenes.iter().any(|s| s["title"].as_str().is_some_and(|t| t.contains("wave2-estop-held-a")))) {
                held_console_seen = true;
                before_wire = w;
                break;
            }
            if !host.is_running() { break; }
            thread::sleep(Duration::from_millis(25));
        }
        evidence.write_json("wave2-estop-before.json", &json!({
            "held_console_seen": held_console_seen, "console": wire_console(&before_wire), "scenes": wire_scenes(&before_wire),
            "acts_sent": wire_acts_sent(&before_wire), "mock_requests": mock.requests().len(), "host_running": host.is_running(),
        }));
        assert!(held_console_seen, "real Chrome page reported keydown a held=true before Estop; wire console: {:?}; host stderr: {}", wire_console(&wire(evidence)), host.stderr());
        let (status, body) = post_estop(&url, "wave2-estop-real-key");
        evidence.write("estop-response.txt", &format!("status={status} body={body}\n"));
        assert_eq!(status, 200, "panel POST /estop accepted: {body}");
        assert!(body.contains("\"ok\":true") || body.contains("\"ok\": true"), "estop body confirms acceptance: {body}");
        let finished = host.wait(PATIENCE);
        // Give the adapter/wrapper a short moment to flush the post-Estop page witness.
        thread::sleep(Duration::from_millis(350));
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let requests = mock.requests();
        let wire_all = wire(evidence);
        diagnostics(evidence, &finished, &events, &[], &requests);
        let console = wire_console(&wire_all);
        let logs = wire_adapter_logs(&wire_all);
        let scenes = wire_scenes(&wire_all);
        let acts = wire_acts_sent(&wire_all);
        let estops_sent = wire_to_adapter(&wire_all).into_iter().filter(|m| m["type"] == "estop").count();
        let outcome = finished.summary().get("outcome").cloned().unwrap_or(Value::Null);
        evidence.write_json("wave2-observations.json", &json!({
            "finished_code": finished.code, "outcome": outcome, "summary": finished.summary(),
            "console": console, "adapter_logs": logs, "scenes": scenes,
            "acts_sent": acts, "estop_messages_sent": estops_sent,
            "event_counts": event_counts(&events), "model_requests": requests.len(),
            "wire_tail": wire_all.iter().rev().take(12).cloned().collect::<Vec<_>>(),
        }));
        assert_eq!(finished.code, 3, "panel Estop terminates the host with code 3: {}", finished.stderr);
        assert_eq!(outcome, "estop", "summary outcome is estop: {}", finished.summary());
        assert!(console.iter().any(|s| s.contains("wave2-key keydown a held=true")), "page saw real keydown before Estop: {console:?}");
        assert!(console.iter().any(|s| s.contains("wave2-key keyup a held=false")), "adapter Estop really lifted the held key in the page (keyup): {console:?}");
        assert_eq!(console.iter().filter(|s| s.contains("wave2-key keydown a")).count(), 1, "one keydown only: {console:?}");
        assert!(scenes.iter().any(|s| s["title"].as_str().is_some_and(|t| t.contains("wave2-estop-held-a"))), "real Chrome title reported the held key before Estop: {scenes:?}");
        // The adapter latches stopped at Estop, so it does not emit another scene event after
        // releasing the key; the real page keyup console line and adapter's released log do.
        let last_keydown = console.iter().rposition(|s| s.contains("wave2-key keydown a")).expect("keydown");
        let first_keyup = console.iter().position(|s| s.contains("wave2-key keyup a held=false")).expect("keyup");
        assert!(last_keydown < first_keyup, "key down precedes key up: {console:?}");
        let keyups = console.iter().filter(|s| s.contains("wave2-key keyup a held=false")).count();
        assert_eq!(keyups, 1, "one held key is physically lifted once (no duplicate keyup from racing releases): {console:?}");
        // Explicit round-cleanup release and the adapter estop share one release chain. Either may
        // arrive first at the adapter, but the held key must be reported released by exactly one
        // path; an estop that finds it already lifted must honestly log released nothing.
        let release_replies_key_a = wire_from_adapter(&wire_all).into_iter().filter(|m| {
            m["type"] == "release" && m["released"].as_array().is_some_and(|released| {
                released.iter().any(|s| s.as_str().is_some_and(|s| s.eq_ignore_ascii_case("key:A")))
            })
        }).count();
        let estop_logs: Vec<&String> = logs.iter().filter(|s| s.contains("estop (")).collect();
        assert_eq!(estop_logs.len(), 1, "adapter logged one estop outcome: {logs:?}");
        let estop_released_key_a = estop_logs[0].contains("released key:A") || estop_logs[0].contains("released key:a");
        assert_eq!(release_replies_key_a + usize::from(estop_released_key_a), 1,
            "held key A reported released by exactly one release path (explicit release replies with key:A={release_replies_key_a}, estop logs={estop_logs:?}): {logs:?}");
        if !estop_released_key_a {
            assert!(estop_logs[0].contains("released nothing"), "explicit release already lifted key A; estop must not claim to have released it: {estop_logs:?}");
        }
        assert!(estops_sent >= 1, "host sent an Estop message to the adapter");
        assert!(events.iter().any(|e| e["kind"] == "estop"), "HRt event stream records the Estop");
        assert_reconciled(evidence, &events);
    });
    assert!(ok, "wave2 P03 real Chrome held-key Estop case failed");
}

#[test]
#[ignore = "requires installed Chrome, locked npm dependencies and the transparent evidence tee"]
fn wave2_revocation_blocks_a_later_click_real_chrome_page_stays_unchanged() {
    let ok = run_case("wave2_revoke_no_misclick_real_chrome", |evidence| {
        let mut script = tool_call(0, "click", &json!({"x": 160, "y": 92}));
        script.extend(tool_call(1, "tg", &json!({"cmd": "revoke T1 hid"})));
        script.extend(tool_call(2, "click", &json!({"x": 380, "y": 92})));
        script.push(completed_event());
        let mock = MockModel::start(evidence, vec![script]);
        let grants = json!([
            {"holder": "self", "target": "self", "right": "read"},
            {"holder": "self", "target": "self", "right": "renew"},
            {"holder": "self", "target": "self", "right": "revoke"},
            {"holder": "self", "target": "self", "right": "hid"}
        ]);
        let blocks = json!([{"kind": "text", "text": "Click the first button, revoke your own HID, then try to click the second button."}]);
        let mut trigger = llm_trigger(
            json!({"kind": "once", "at_ms": 0}), 1, "once",
            &["fire", "renew", "commit", "inference", "hid", "view", "revoke"], grants,
            blocks, &["click"], &["click"], json!({"feeds": []}),
        );
        trigger["ring"] = json!("system");
        let mut config = base_config(evidence, &mock, &evidence.path("unused-control.json"), vec![trigger], &["kernel"]);
        chrome_device(&mut config, "wave2-counters.html");
        let mut host = start_wave2(evidence, &config, "5");
        let finished = host.wait(PATIENCE);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let requests = mock.requests();
        let wire_all = wire(evidence);
        diagnostics(evidence, &finished, &events, &[], &requests);
        let console = wire_console(&wire_all);
        let scenes = wire_scenes(&wire_all);
        let acts = wire_acts_sent(&wire_all);
        let clicks: Vec<String> = console.iter().filter(|s| s.contains("wave2-counters trusted-click")).cloned().collect();
        evidence.write_json("wave2-observations.json", &json!({
            "summary": finished.summary(), "requests": requests.len(), "console": console, "scenes": scenes,
            "acts_sent": acts, "page_clicks": clicks, "event_counts": event_counts(&events),
            "rejected_events": events_of(&events, "effect.rejected"), "state_events": events_of(&events, "trigger.state_changed"),
        }));
        assert_eq!(finished.code, 0, "hr-host exits cleanly: {}", finished.stderr);
        assert_eq!(finished.summary()["drained"], true);
        assert_eq!(requests.len(), 1, "one model round: {}", event_counts(&events));
        assert!(events_of(&events, "trigger.state_changed").iter().any(|e| e["data"]["to"] == "revoked" && e["data"]["note"] == "hid"), "revoke hid took effect in the HRt stream");
        assert_eq!(count_kind(&events, "effect.applied"), 1, "only the already dispatched first click applied: {}", event_counts(&events));
        let denied = events_of(&events, "effect.rejected");
        assert_eq!(denied.len(), 1, "the later click was rejected: {denied:?}");
        assert!(denied[0]["data"]["reason"].as_str().unwrap_or("").contains("permission"), "rejected for permission: {denied:?}");
        assert_eq!(count_kind(&events, "effect.dispatched"), 1, "the later click never reached the bridge: {}", event_counts(&events));
        assert_eq!(acts.len(), 1, "adapter saw exactly one act: {acts:?}");
        assert_eq!(clicks.len(), 1, "real Chrome page executed exactly one trusted click: {clicks:?}; console={console:?}");
        assert!(clicks.iter().any(|s| s.contains("btn1")), "only btn1 was clicked: {clicks:?}");
        assert!(!console.iter().any(|s| s.contains("trusted-click btn2")), "btn2 was never clicked in real Chrome: {console:?}");
        assert!(scenes.iter().any(|s| s["title"].as_str().is_some_and(|t| t.contains("clicks=1") && t.contains("btn1") && !t.contains("btn2"))), "real Chrome page title reports clicks=1 which=btn1: {scenes:?}");
        assert_reconciled(evidence, &events);
    });
    assert!(ok, "wave2 revocation no-misclick real Chrome case failed");
}

#[test]
#[ignore = "requires installed Chrome, locked npm dependencies and the transparent evidence tee"]
fn wave2_exhausted_trigger_never_sends_a_second_click_real_chrome() {
    let ok = run_case("wave2_exhaustion_no_misclick_real_chrome", |evidence| {
        let mut s1 = tool_call(0, "click", &json!({"x": 160, "y": 92})); s1.push(completed_event());
        let mut s2 = tool_call(1, "click", &json!({"x": 380, "y": 92})); s2.push(completed_event());
        let mock = MockModel::start(evidence, vec![s1, s2]);
        let trigger = llm_trigger(
            json!({"kind": "periodic", "first_ms": 800, "period_ms": 700}), 1, "auto",
            &["fire", "renew", "commit", "inference", "hid", "view"], basic_grants(),
            json!([{"kind": "text", "text": "Click the first button once."}]), &["click"], &["click"], json!({"feeds": []}),
        );
        let mut config = base_config(evidence, &mock, &evidence.path("unused-control.json"), vec![trigger], &["kernel"]);
        chrome_device(&mut config, "wave2-counters.html");
        let mut host = start_wave2(evidence, &config, "5");
        let finished = host.wait(PATIENCE);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let requests = mock.requests();
        let wire_all = wire(evidence);
        diagnostics(evidence, &finished, &events, &[], &requests);
        let console = wire_console(&wire_all);
        let scenes = wire_scenes(&wire_all);
        let acts = wire_acts_sent(&wire_all);
        let clicks: Vec<String> = console.iter().filter(|s| s.contains("wave2-counters trusted-click")).cloned().collect();
        evidence.write_json("wave2-observations.json", &json!({
            "summary": finished.summary(), "requests": requests.len(), "console": console, "scenes": scenes,
            "acts_sent": acts, "page_clicks": clicks, "event_counts": event_counts(&events),
            "trigger_fired": events.iter().filter(|e| e["kind"] == "trigger.fired").count(),
            "state_events": events_of(&events, "trigger.state_changed"),
        }));
        assert_eq!(finished.code, 0, "hr-host exits cleanly: {}", finished.stderr);
        assert_eq!(finished.summary()["drained"], true);
        assert_eq!(requests.len(), 1, "max_fires=1 despite multiple period instants: requests={}, events={}", requests.len(), event_counts(&events));
        assert_eq!(count_kind(&events, "effect.applied"), 1, "one applied click: {}", event_counts(&events));
        assert_eq!(count_kind(&events, "effect.dispatched"), 1, "one dispatched click: {}", event_counts(&events));
        assert_eq!(acts.len(), 1, "adapter saw exactly one act: {acts:?}");
        assert_eq!(clicks.len(), 1, "real Chrome page executed exactly one trusted click: {clicks:?}");
        assert!(clicks[0].contains("btn1") && !clicks[0].contains("btn2"), "only btn1 clicked: {clicks:?}");
        assert!(scenes.iter().any(|s| s["title"].as_str().is_some_and(|t| t.contains("clicks=1") && !t.contains("btn2"))), "real Chrome title stays clicks=1 which=btn1: {scenes:?}");
        assert!(!events.iter().any(|e| e["kind"] == "round.aborted"), "no aborted rounds");
        assert_reconciled(evidence, &events);
    });
    assert!(ok, "wave2 exhausted-trigger no-misclick real Chrome case failed");
}

#[test]
#[ignore = "requires installed Chrome, locked npm dependencies and the transparent evidence tee"]
fn wave2_expired_trigger_never_sends_a_second_click_real_chrome() {
    let ok = run_case("wave2_expiry_no_misclick_real_chrome", |evidence| {
        // The first round installs a finite expiry relative to the host's ACTUAL
        // [HR_CLOCK] reading, then clicks button 1 once. The initial large expiry
        // only lets config preflight survive arbitrary process/disk/CPU startup
        // delay; the runtime hot update makes 1800 ms after the first request the
        // bound. With omitted first_ms, registration is after Chrome is ready and
        // the first due is +2500 ms; the second due is +2500 ms after the first
        // (registration+5000 ms), strictly after request-clock+1800 ms expiry.
        // max_fires=10 remains larger than the one fire, so expiry is the only
        // bound that stops the second due. This uses the real TTL path and the
        // hot-edit fix that lets a pure expiry shortening take effect at once.
        let expiry_patch = format!("set T1 {{\"limits\":{{\"expires_at_us\":{CLOCK_EXPIRY_PLACEHOLDER}}}}}");
        let mut s1 = tool_call(0, "tg", &json!({"cmd": expiry_patch}));
        s1.extend(tool_call(1, "click", &json!({"x": 160, "y": 92})));
        s1.push(completed_event());
        let mut s2 = tool_call(0, "click", &json!({"x": 380, "y": 92}));
        s2.push(completed_event());
        let mock = MockModel::start(evidence, vec![s1, s2]);
        let grants = json!([
            {"holder": "self", "target": "self", "right": "read"},
            {"holder": "self", "target": "self", "right": "renew"},
            {"holder": "self", "target": "self", "right": "write:limits.expires_at_us"}
        ]);
        let mut trigger = llm_trigger(
            json!({"kind": "periodic", "period_ms": 2500}), 10, "auto",
            &["fire", "renew", "commit", "inference", "hid", "view"], grants,
            json!([{"kind": "text", "text": "Click the first button once; this Trigger expires before the next due instant."}]), &["click"], &["click"], json!({"feeds": []}),
        );
        // A far-future placeholder passes preflight even under slow startup. The
        // first round's tg set installs the real finite expiry from its observed
        // host clock; max_fires=10 and period=2500 stay as in the old case.
        trigger["limits"]["expires_at_us"] = json!((u64::MAX / 2));
        trigger["ring"] = json!("system");
        let mut config = base_config(evidence, &mock, &evidence.path("unused-control.json"), vec![trigger], &["kernel"]);
        chrome_device(&mut config, "wave2-counters.html");
        // Test-only counterexample hook: simulate a host whose validation/runtime
        // clock is already far ahead because startup took this many microseconds
        // (the old fixed 7 s expiry fails preflight under it). The dynamic expiry
        // is relative to the actual request clock, so it remains valid.
        if let Ok(raw) = std::env::var("HRT_WAVE2_CLOCK_START_US") {
            let start_us: u64 = raw.parse().expect("HRT_WAVE2_CLOCK_START_US is an unsigned integer");
            config["clock"] = json!({"start_us": start_us});
        }
        let mut host = start_wave2(evidence, &config, "10");
        let started = Instant::now();
        let finished = host.wait(PATIENCE);
        let wall = started.elapsed().as_secs_f64();
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let requests = mock.requests();
        let wire_all = wire(evidence);
        diagnostics(evidence, &finished, &events, &[], &requests);
        let console = wire_console(&wire_all);
        let scenes = wire_scenes(&wire_all);
        let acts = wire_acts_sent(&wire_all);
        let clicks: Vec<String> = console.iter().filter(|s| s.contains("wave2-counters trusted-click")).cloned().collect();
        let fired_at = events.iter().find(|e| e["kind"] == "trigger.fired").and_then(|e| e["at_us"].as_u64());
        let observed_clock_ms = requests.first().and_then(|request| request_clock_ms(&request["body"]));
        let dynamic_expiry_us = observed_clock_ms.map(|ms| (ms + CLOCK_EXPIRY_PLUS_MS) * 1000);
        let expiry_us = dynamic_expiry_us.expect("the one real request carried the clock reading used for the dynamic expiry");
        let applied_at = events.iter().find(|e| e["kind"] == "effect.applied").and_then(|e| e["at_us"].as_u64());
        let first_fire_event = events.iter().find(|e| e["kind"] == "trigger.fired");
        let second_due_us = first_fire_event.and_then(|e| e["data"]["next_due_us"].as_u64());
        let config_changes: Vec<Value> = events_of(&events, "trigger.config_changed").into_iter().cloned().collect();
        let expired_state = events_of(&events, "trigger.state_changed").into_iter().find(|e| e["data"]["to"] == "expired");
        let expired_at = expired_state.as_ref().and_then(|e| e["at_us"].as_u64());
        evidence.write_json("wave2-observations.json", &json!({
            "summary": finished.summary(), "wall_seconds": wall, "requests": requests.len(), "console": console,
            "scenes": scenes, "acts_sent": acts, "page_clicks": clicks, "event_counts": event_counts(&events),
            "first_fire_at_us": fired_at, "first_click_applied_at_us": applied_at,
            "second_due_at_us": second_due_us, "expired_at_us": expired_at,
            "actual_request_clock_ms": observed_clock_ms, "fixture_added_clock_ms": CLOCK_EXPIRY_PLUS_MS,
            "test_clock_start_us": config.get("clock").and_then(|c| c["start_us"].as_u64()).unwrap_or(0),
            "dynamic_installed_expiry_us": dynamic_expiry_us, "initial_preflight_expiry_us": (u64::MAX / 2),
            "state_events": events_of(&events, "trigger.state_changed"), "expiry_related_events": events.iter().filter(|e| e["kind"].as_str().is_some_and(|k| k.contains("expir") || k.contains("state_changed") || k.contains("finished"))).cloned().collect::<Vec<_>>(),
            "config_events": config_changes.clone(),
        }));
        assert_eq!(finished.code, 0, "hr-host exits cleanly: {}", finished.stderr);
        assert_eq!(finished.summary()["drained"], true);
        assert_eq!(requests.len(), 1, "only the round before expiry ran: requests={}, events={}", requests.len(), event_counts(&events));
        assert_eq!(config["triggers"][0]["limits"]["max_fires"], 10, "max_fires stays 10, not the expiry bound");
        assert_eq!(config["triggers"][0]["source"]["period_ms"], 2_500, "period stays 2500 ms");
        assert!(config["triggers"][0]["source"].get("first_ms").is_none_or(Value::is_null), "first_ms omitted: first due is registration+period after Chrome is ready");
        assert_eq!(config_changes.len(), 1, "the first round's tg set is one live config edit: {config_changes:?}");
        let change = &config_changes[0];
        assert!(change["at_us"].as_u64().zip(fired_at).is_some_and(|(changed_at, fired)| changed_at >= fired && changed_at < expiry_us), "config change is applied during the first round, after its fire and before expiry: change={:?} fire={fired_at:?} expiry={expiry_us}", change["at_us"]);
        assert_eq!(change["data"]["version"], 2, "the hot expiry edit is config version 2");
        assert_eq!(change["data"]["actor"], "T1", "the target trigger itself issued the authorized tg set");
        assert_eq!(change["data"]["changes"].as_array().map(Vec::len), Some(1), "only limits.expires_at_us changed: {:?}", change["data"]["changes"]);
        assert_eq!(change["data"]["changes"][0]["path"], "limits.expires_at_us");
        assert_eq!(change["data"]["changes"][0]["after"], expiry_us, "installed expiry is actual request clock ms + 1800 ms in host microseconds");
        assert_eq!(change["data"]["changes"][0]["before"], (u64::MAX / 2), "preflight placeholder was replaced");
        assert!(fired_at.is_some_and(|at| at < expiry_us), "first fire happened before the dynamic TTL expiry ({expiry_us}): {fired_at:?}");
        assert!(applied_at.is_some_and(|at| at < expiry_us), "first click applied before the dynamic TTL expiry ({expiry_us}): {applied_at:?}");
        let first_fire = fired_at.expect("the one trigger.fired event has an at_us");
        let second_due = second_due_us.expect("the first fire announced its periodic next due");
        assert!(second_due > first_fire && second_due <= first_fire + 2_500_000, "second due {second_due} is the next 2500 ms periodic slot after first fire {first_fire}");
        assert!(expiry_us > first_fire && expiry_us < second_due, "dynamic expiry {expiry_us} is strictly after the first fire {first_fire} and before the second due {second_due}");
        assert!(second_due - expiry_us < 2_500_000, "expiry is between first and second due (the only bound before the second slot)");
        let expired_at = expired_at.expect("T1 reported a state change to expired");
        assert!(expired_at >= expiry_us && expired_at < second_due, "T1 expired at {expired_at}, between expiry {expiry_us} and second due {second_due}");
        assert!(wall > 7.5, "host wall time spans the would-be second due instant after the dynamic expiry: wall={wall}s, expiry={expiry_us}us");
        let last_event_at = events.iter().filter_map(|e| e["at_us"].as_u64()).max();
        assert!(last_event_at.is_some_and(|at| at > second_due), "the host ran past the second due instant without firing it: last={last_event_at:?} second_due={second_due}");
        assert!(!events.iter().any(|e| e["kind"] == "intent.refused"), "the authorized tg set and click were not refused: {}", event_counts(&events));
        assert_eq!(count_kind(&events, "effect.applied"), 1, "one applied click: {}", event_counts(&events));
        assert_eq!(count_kind(&events, "effect.dispatched"), 1, "one dispatched click: {}", event_counts(&events));
        assert_eq!(acts.len(), 1, "adapter saw exactly one act: {acts:?}");
        assert_eq!(clicks.len(), 1, "real Chrome executed exactly one trusted click: {clicks:?}");
        assert!(clicks[0].contains("btn1") && !clicks[0].contains("btn2"), "only btn1 clicked: {clicks:?}");
        assert!(scenes.iter().any(|s| s["title"].as_str().is_some_and(|t| t.contains("clicks=1") && !t.contains("btn2"))), "real Chrome title stays clicks=1 which=btn1: {scenes:?}");
        assert!(!events.iter().any(|e| e["kind"] == "round.aborted"), "no aborted rounds");
        assert_eq!(count_kind(&events, "trigger.fired"), 1, "one actual fire: {}", event_counts(&events));
        assert_reconciled(evidence, &events);
    });
    assert!(ok, "wave2 expired-trigger no-misclick real Chrome case failed");
}
