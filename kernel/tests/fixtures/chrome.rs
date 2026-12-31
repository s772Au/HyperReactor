// Use the shipped Playwright adapter in a new temporary profile. The only
// page is a local test document. Its color is an independent witness that
// Chrome delivered exactly one trusted click to the intended element.
use super::*;

// HRT_TEST_CHANNEL=msedge, HRT_TEST_VIEWPORT=WxH|native and
// HRT_TEST_DEVICE_SCALE_FACTOR=<n> run the same cases with another installed
// channel, viewport or display scaling instead of the defaults.
fn requested_channel(config: &Value) -> &str {
    config["device"]["channel"].as_str().unwrap_or("chrome")
}

#[test]
fn ring2_requested_channel_follows_the_final_device_config() {
    let mut config = json!({"device":{}});
    assert_eq!(requested_channel(&config), "chrome");
    config["device"]["channel"] = Value::Null;
    assert_eq!(requested_channel(&config), "chrome");
    config["device"]["channel"] = json!("msedge");
    for channel in [None, Some("")] {
        super::apply_test_channel(&mut config, channel);
        assert_eq!(requested_channel(&config), "msedge");
    }
    super::apply_test_channel(&mut config, Some("custom-channel"));
    assert_eq!(requested_channel(&config), "custom-channel");
}

// Chrome startup precedes registration and can consume the entire pre-roll
// of an absolute first_ms. All five cases use one period from registration.
// A large test clock offset exercises this boundary without a slow machine.
fn write_chrome_config(evidence: &Evidence, config: &mut Value) -> PathBuf {
    if let Ok(raw) = std::env::var("HRT_TEST_CHROME_CLOCK_START_US") {
        let start_us: u64 = raw.parse().expect("unsigned Chrome test clock offset");
        config["clock"] = json!({"start_us": start_us});
    }
    super::apply_test_device_overrides(config);
    write_config(evidence, config)
}

#[test]
#[ignore = "requires installed Chrome and npm dependencies; run npm run test:browser"]
fn receipt_and_next_frame_agree() {
    check_click(true)
}

#[test]
#[ignore = "requires installed Chrome and npm dependencies; run npm run test:browser"]
fn unidentified_click_is_denied_and_pixels_stay_blue() {
    check_click(false)
}

fn current_content(req: &Value) -> &[Value] {
    let suffix = req["body"]["input"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|part| part["role"] == "user")
        .expect("current input");
    suffix["content"].as_array().unwrap()
}

fn sample(req: &Value) -> ([u8; 3], String) {
    use base64::Engine as _;
    let content = current_content(req);
    let url = content
        .iter()
        .find_map(|v| v["image_url"].as_str())
        .expect("missing current ROI");
    let jpeg = base64::engine::general_purpose::STANDARD
        .decode(url.strip_prefix("data:image/jpeg;base64,").unwrap())
        .unwrap();
    let rgba = hyperreactor_kernel::media::codec::decode_jpeg(&jpeg, 128, 96).unwrap();
    let index = 4 * (48 * 128 + 64);
    let receipt = content
        .iter()
        .filter_map(|p| p["text"].as_str())
        .find(|s| s.contains(" click ") && s.contains(" reported="))
        .unwrap_or_default()
        .to_owned();
    (rgba[index..index + 3].try_into().unwrap(), receipt)
}

#[test]
#[ignore = "requires an installed Chromium channel and npm dependencies; run npm run test:ring2"]
fn ring2_first_symbol_precedes_stream_end() {
    let ok = run_case("browser_ring2_first_symbol", |evidence| {
        let mut config: Value =
            serde_json::from_str(include_str!("../../../browser/check-reaction.json")).unwrap();
        let start = evidence.path("start.gate");
        let end = evidence.path("end.gate");
        let mock = MockModel::start(
            evidence,
            vec![vec![
                text_event("X").before(&start),
                completed_event().before(&end),
            ]],
        );
        // Exercise the operator's config without reading a live key or using the network.
        let model = &mut config["model"];
        assert_eq!(model["provider"], "opendesign-amr");
        assert_eq!(model["key_env"], "HRT_REACTION_KEY");
        assert!(mock.base_url().starts_with("http://127.0.0.1:"));
        model.as_object_mut().unwrap().remove("key_env");
        model["base_url"] = json!(mock.base_url());
        model["key_file"] = json!("key.txt");
        evidence.write("key.txt", "offline-test-only-not-a-secret\n");
        for (field, file) in [("adapter", "adapter.mjs"), ("url", "check-reaction.html")] {
            assert_eq!(config["device"][field], file);
            config["device"][field] = json!(text(&repo().join("browser").join(file)));
        }
        config["device"]["headless"] = json!(std::env::var_os("HRT_TEST_HEADED").is_none());
        config["obs"]["dir"] = json!(text(&evidence.path("obs")));
        let path = write_chrome_config(evidence, &mut config);
        let mut host = Running::start(
            evidence,
            &path,
            &["--panel-port", "0", "--self-test"],
            &[("HRT_SELF_TEST_SECONDS", "12")],
        );
        let url = host.panel_url();
        let requests = mock.wait_requests(1, Duration::from_secs(8));
        assert_eq!(requests.len(), 1, "{}", host.stderr());
        let body = &requests[0]["body"];
        assert_eq!(body["model"], "minimax-m4");
        assert_eq!(body["reasoning"]["effort"], "low");
        assert_eq!(body["stream"], true);
        assert!(!body["instructions"].as_str().unwrap().contains("renew"));
        assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
        let menu = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["content"].as_array())
            .flatten()
            .filter_map(|c| c["text"].as_str())
            .filter(|s| s.contains("Actions:"))
            .collect::<Vec<_>>();
        assert_eq!(menu, ["Actions: [X=confirm blue button]"]);
        if !current_content(&requests[0]).iter().any(|part| part["image_url"].is_string()) {
            // A panic before shutdown can leave the batched JSONL log empty.
            // Keep the live snapshot as well, without retrying the request.
            panel_evidence(evidence, &url);
        }
        let (before, _) = sample(&requests[0]);
        assert!(before[2] > 170 && before[1] < 130);
        // Hold the terminal SSE frame until the running panel reports a real effect.
        let sent = Instant::now();
        evidence.write("start.gate", "go");
        let live = wait_panel_events(&host, &url, Duration::from_secs(4), |events| {
            count_kind(events, "effect.applied") > 0
        });
        let observed = sent.elapsed();
        evidence.write("end.gate", "go");
        evidence.write_json("panel-before-completion.json", &json!(live));
        let finished = host.wait(PATIENCE);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        diagnostics(evidence, &finished, &events, &[], &mock.requests());
        assert_eq!(finished.code, 0, "{}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["drained"], true);
        let engine = &summary["device"]["engine"];
        let requested = requested_channel(&config);
        assert_eq!(engine["channel"], requested);
        for field in ["product", "version"] {
            assert!(engine[field].as_str().is_some_and(|s| !s.trim().is_empty()), "{engine}");
        }
        println!("BROWSER {}", json!({
            "channel": requested, "product": engine["product"], "version": engine["version"]
        }));
        assert_eq!(mock.requests().len(), 1);
        assert_eq!(count_kind(&live, "effect.applied"), 1);
        assert_eq!(count_kind(&live, "round.finished"), 0);
        assert_eq!(count_kind(&events, "effect.applied"), 1);
        assert_eq!(count_kind(&events, "round.finished"), 1);
        let created = events.iter().find(|e| e["kind"] == "trigger.created").unwrap();
        let assembled = events.iter().find(|e| e["kind"] == "round.assembled").unwrap();
        let media = &assembled["data"]["media"][0];
        let due = created["at_us"].as_u64().unwrap() + 3_000_000;
        assert_eq!(media["anchor_us"], due, "one period from registration");
        assert_eq!(media["complete"], true, "{media}");
        assert_eq!(media["unique"], 2, "both samples are real and distinct");
        assert_eq!(media["ready_hits"], 1, "pre-encoded ROI served at the deadline");
        assert_eq!(media["post_trigger_encodes"], 0);
        assert!(media["frame_times_us"].as_array().unwrap().iter()
            .all(|t| t.as_u64().unwrap() <= due), "no frame from the future");
        assert_reconciled(evidence, &events);
        println!(
            "CHROME symbol=X before={before:?} panel_applied_before_completion=true gate_to_panel={observed:?}"
        );
    });
    assert!(ok);
}

fn check_click(allow_coordinates: bool) {
    let name = if allow_coordinates {
        "browser_receipt_and_next_frame_agree"
    } else {
        "browser_unidentified_click_is_denied"
    };
    let ok = run_case(name, |evidence| {
        let page = repo().join("browser/check-reaction.html");
        let mut first = tool_call(0, "click", &json!({"x":96,"y":80}));
        first.push(completed_event());
        let mock = MockModel::start(
            evidence,
            vec![first, vec![text_event("done"), completed_event()]],
        );
        let trigger = llm_trigger(
            json!({"kind":"periodic","period_ms":2500}),
            2,
            "auto",
            &["fire", "renew", "commit", "inference", "hid", "view"],
            basic_grants(),
            json!([{"kind":"text","text":"Confirm once."},{"kind":"receipts","source":"receipts"}]),
            &["click"],
            &["click"],
            json!({"feeds":[{"id":1,"formats":["raw"],
                "roi":{"x":32,"y":32,"w":128,"h":96},
                "window":{"preroll_ms":1000,"fps":1}}]}),
        );
        let mut config = base_config(evidence, &mock, &page, vec![trigger], &["kernel"]);
        config["device"]["adapter"] = json!(text(&repo().join("browser/adapter.mjs")));
        config["device"]["url"] = json!(text(&page));
        config["device"]["headless"] = json!(std::env::var_os("HRT_TEST_HEADED").is_none());
        // Test-only exceptions for file: and a coordinate click on this
        // fixed document. Keep foreground and other production checks on.
        config["security"]["policy"] = json!({"rules":{"url_scheme":"off"}});
        if allow_coordinates {
            config["security"]["policy"]["rules"]["unidentified_target"] = json!("off");
        }
        let path = write_chrome_config(evidence, &mut config);
        let mut host = Running::start(
            evidence,
            &path,
            &["--panel-port", "0", "--self-test"],
            &[("HRT_SELF_TEST_SECONDS", "10")],
        );
        let finished = host.wait(PATIENCE);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &events, &[], &requests);
        assert_eq!(finished.code, 0, "{}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["drained"], true);
        assert_eq!(requests.len(), 2, "{summary}");
        assert_eq!(count_kind(&events, "round.finished"), 2, "{summary}");
        let expected = usize::from(allow_coordinates);
        assert_eq!(
            count_kind(&events, "effect.dispatched"),
            expected,
            "{summary}"
        );
        assert_eq!(count_kind(&events, "effect.applied"), expected, "{summary}");
        let (before, prior) = sample(&requests[0]);
        let (after, receipt) = sample(&requests[1]);
        println!("CHROME before={before:?} after={after:?} receipt={receipt:?}");
        assert!(prior.is_empty());
        let status = if allow_coordinates {
            "click Success reported=true"
        } else {
            "click Failed reported=false"
        };
        assert!(receipt.ends_with(status), "wrong click receipt: {receipt}");
        assert!(
            before[2] > 170 && before[1] < 130,
            "expected blue: {before:?}"
        );
        if allow_coordinates {
            assert!(
                after[1] > 160 && after[2] < 140,
                "expected green: {after:?}"
            );
        } else {
            assert!(after[2] > 170 && after[1] < 130, "expected blue: {after:?}");
            assert!(
                events
                    .iter()
                    .any(|event| event.to_string().contains("unidentified_target")),
                "no positive evidence of an unidentified_target refusal: {summary}"
            );
        }
        assert_reconciled(evidence, &events);
    });
    assert!(ok);
}

/// A real Chrome navigation is reported as an unsolicited navigation event followed
/// by a scene event. The host must re-baseline on the new document: a round
/// planned afterwards is judged on the new URL/epoch/revision and succeeds,
/// while a page that only shows instructions in its text grants nothing.
#[test]
#[ignore = "requires installed Chrome and npm dependencies; run npm run test:browser"]
fn a_fresh_round_after_real_navigation_is_judged_on_the_new_page() {
    let ok = run_case("browser_navigation_rebaselines_the_scene", |evidence| {
        let page = repo().join("browser/safety-navigation.html");
        let mut first = tool_call(0, "click", &json!({"x":96,"y":80}));
        first.push(completed_event());
        let mut second = tool_call(0, "click", &json!({"x":96,"y":80}));
        second.push(completed_event());
        let third = vec![text_event("done"), completed_event()];
        let mock = MockModel::start(evidence, vec![first, second, third]);
        let trigger = llm_trigger(
            json!({"kind":"periodic","period_ms":2500}),
            3,
            "auto",
            &["fire", "renew", "commit", "inference", "hid", "view"],
            basic_grants(),
            json!([{"kind":"text","text":"Confirm once."},{"kind":"receipts","source":"receipts"}]),
            &["click"],
            &["click"],
            json!({"feeds":[{"id":1,"formats":["raw"],
                "roi":{"x":32,"y":32,"w":128,"h":96},
                "window":{"preroll_ms":1000,"fps":1}}]}),
        );
        let mut config = base_config(evidence, &mock, &page, vec![trigger], &["kernel"]);
        config["device"]["adapter"] = json!(text(&repo().join("browser/adapter.mjs")));
        config["device"]["url"] = json!(text(&page));
        config["device"]["headless"] = json!(std::env::var_os("HRT_TEST_HEADED").is_none());
        // Test-only exception for file: and the fixed coordinate click. Every
        // other rule (foreground, capability, scene identity, revision) stays on.
        config["security"]["policy"] = json!({"rules":{"url_scheme":"off","unidentified_target":"off"}});
        let path = write_chrome_config(evidence, &mut config);
        let mut host = Running::start(
            evidence,
            &path,
            &["--panel-port", "0", "--self-test"],
            &[("HRT_SELF_TEST_SECONDS", "13")],
        );
        let finished = host.wait(PATIENCE);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &events, &[], &requests);
        assert_eq!(finished.code, 0, "{}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["drained"], true, "{summary}");
        assert_eq!(requests.len(), 3, "{summary}");
        assert_eq!(count_kind(&events, "round.finished"), 3, "{summary}");
        assert_eq!(count_kind(&events, "effect.dispatched"), 2, "{summary}");
        assert_eq!(count_kind(&events, "effect.applied"), 2, "{summary}");
        assert_eq!(count_kind(&events, "effect.rejected"), 0, "{summary}");
        let (navigation_page, prior) = sample(&requests[0]);
        let (target_page, first_receipt) = sample(&requests[1]);
        let (after_click, second_receipt) = sample(&requests[2]);
        println!(
            "CHROME navigation_page={navigation_page:?} target_page={target_page:?} after_click={after_click:?} first_receipt={first_receipt:?} second_receipt={second_receipt:?}"
        );
        assert!(prior.is_empty());
        assert!(
            first_receipt.ends_with("click Success reported=true"),
            "the navigation click must be a real applied effect: {first_receipt}"
        );
        assert!(
            second_receipt.ends_with("click Success reported=true"),
            "a fresh round after navigation must be judged on the new scene: {second_receipt}"
        );
        assert!(
            navigation_page[2] > 170 && navigation_page[0] < 130,
            "expected the blue navigation page before the first click: {navigation_page:?}"
        );
        assert!(
            target_page[0] > 180 && target_page[1] < 90 && target_page[2] < 90,
            "the second round's frame must show the red target page: {target_page:?}"
        );
        assert!(
            after_click[1] > 160 && after_click[0] < 90 && after_click[2] < 140,
            "the second click must turn the target green: {after_click:?}"
        );
        assert_reconciled(evidence, &events);
    });
    assert!(ok);
}

/// R2 B1 (real Chrome, Model path): a trusted click reloads the exact same URL
/// into a new document. The adapter reports a new epoch/revision; after the
/// host re-baselines, a fresh model round is judged on the reloaded document
/// and its click turns the page green. The first document's queued work cannot
/// migrate: a stale epoch/revision is rejected by the adapter itself (Node
/// regression) and by the host (host_bridge model/program regressions).
#[test]
#[ignore = "requires installed Chrome and npm dependencies; run npm run test:browser"]
fn a_same_url_reload_starts_a_new_epoch_for_a_fresh_model_round() {
    let ok = run_case("browser_same_url_reload_rebaselines_model", |evidence| {
        let page = repo().join("browser/safety-reload.html");
        let mut first = tool_call(0, "click", &json!({"x":96,"y":80}));
        first.push(completed_event());
        let mut second = tool_call(0, "click", &json!({"x":96,"y":80}));
        second.push(completed_event());
        let third = vec![text_event("done"), completed_event()];
        let mock = MockModel::start(evidence, vec![first, second, third]);
        let trigger = llm_trigger(
            json!({"kind":"periodic","period_ms":2500}),
            3,
            "auto",
            &["fire", "renew", "commit", "inference", "hid", "view"],
            basic_grants(),
            json!([{"kind":"text","text":"Reload the same URL, then complete one fresh round."},{"kind":"receipts","source":"receipts"}]),
            &["click"],
            &["click"],
            json!({"feeds":[{"id":1,"formats":["raw"],
                "roi":{"x":32,"y":32,"w":128,"h":96},
                "window":{"preroll_ms":1000,"fps":1}}]}),
        );
        let mut config = base_config(evidence, &mock, &page, vec![trigger], &["kernel"]);
        config["device"]["adapter"] = json!(text(&repo().join("browser/adapter.mjs")));
        config["device"]["url"] = json!(text(&page));
        config["device"]["headless"] = json!(std::env::var_os("HRT_TEST_HEADED").is_none());
        config["security"]["policy"] = json!({"rules":{"url_scheme":"off","unidentified_target":"off"}});
        let path = write_chrome_config(evidence, &mut config);
        let mut host = Running::start(
            evidence,
            &path,
            &["--panel-port", "0", "--self-test"],
            &[("HRT_SELF_TEST_SECONDS", "13")],
        );
        let finished = host.wait(PATIENCE);
        let events = read_jsonl(&evidence.path("obs/events.jsonl"));
        let requests = mock.requests();
        diagnostics(evidence, &finished, &events, &[], &requests);
        assert_eq!(finished.code, 0, "{}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["drained"], true, "{summary}");
        assert_eq!(requests.len(), 3, "{summary}");
        assert_eq!(count_kind(&events, "round.finished"), 3, "{summary}");
        assert_eq!(count_kind(&events, "effect.dispatched"), 2, "{summary}");
        assert_eq!(count_kind(&events, "effect.applied"), 2, "{summary}");
        assert_eq!(count_kind(&events, "effect.rejected"), 0, "{summary}");
        let (before, prior) = sample(&requests[0]);
        let (reloaded, reload_receipt) = sample(&requests[1]);
        let (after, second_receipt) = sample(&requests[2]);
        println!(
            "CHROME same_url_reload before={before:?} reloaded={reloaded:?} after={after:?} first_receipt={reload_receipt:?} second_receipt={second_receipt:?}"
        );
        assert!(prior.is_empty());
        assert!(
            reload_receipt.ends_with("click Success reported=true"),
            "the reload click is a real applied effect: {reload_receipt}"
        );
        assert!(
            second_receipt.ends_with("click Success reported=true"),
            "the fresh round after same-URL reload is judged on the new document: {second_receipt}"
        );
        assert!(before[2] > 170 && before[0] < 130, "expected blue before: {before:?}");
        assert!(reloaded[2] > 170 && reloaded[0] < 130, "the reloaded document starts blue: {reloaded:?}");
        assert!(
            after[1] > 160 && after[0] < 90 && after[2] < 140,
            "the fresh round's click turns the reloaded page green: {after:?}"
        );
        let reload_navs = events.iter().filter(|event| {
            event["kind"] == json!("trigger.fired") || event["event"] == json!("trigger.fired")
        }).count();
        let _ = reload_navs;
        assert_reconciled(evidence, &events);
    });
    assert!(ok);
}
