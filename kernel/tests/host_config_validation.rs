//! Documented `HostConfig::check` validation for the device, capture
//! change-watch, panel and per-model budget sections.

use hyperreactor_kernel::host::config::{ConfigError, DeviceKind, HostConfig};

#[test]
fn device_section_validation_matches_the_documented_contract() {
    let (config, _) = HostConfig::check(r#"{"device":{"url":"about:blank"}}"#, 0)
        .unwrap_or_else(|errors| panic!("minimal browser device: {errors:?}"));
    assert_eq!(config.device.kind, DeviceKind::Browser);
    assert!(config.device.headless);
    assert_eq!(config.device.capture_quality, 90);
    assert_eq!(config.device.viewport, None);
    assert_eq!(config.device.device_scale_factor, None);
    assert_eq!(config.device.user_data_dir, None);
    assert_eq!(config.device.channel, None);
    assert!(config.device.allow_roots.is_empty());
    assert!(config.device.allow_origins.is_empty());

    let (config, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank","headless":false,"capture_quality":100,"viewport":"1280x720","device_scale_factor":1.5,"user_data_dir":"profile","channel":"chrome","allow_roots":["./docs"],"allow_origins":["https://example.test"]}}"#,
        0,
    )
    .unwrap_or_else(|errors| panic!("full browser device: {errors:?}"));
    assert!(!config.device.headless);
    assert_eq!(config.device.capture_quality, 100);
    assert_eq!(config.device.viewport.as_deref(), Some("1280x720"));
    assert_eq!(config.device.device_scale_factor, Some(1.5));
    assert_eq!(config.device.user_data_dir.as_deref(), Some("profile"));
    assert_eq!(config.device.channel.as_deref(), Some("chrome"));
    assert_eq!(config.device.allow_roots, ["./docs"]);
    assert_eq!(config.device.allow_origins, ["https://example.test"]);

    let (config, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank","capture_quality":0,"viewport":"native","device_scale_factor":2.0}}"#,
        0,
    )
    .unwrap_or_else(|errors| panic!("native viewport device: {errors:?}"));
    assert_eq!(config.device.capture_quality, 0);
    assert_eq!(config.device.viewport.as_deref(), Some("native"));
    assert_eq!(config.device.device_scale_factor, Some(2.0));

    let (config, _) = HostConfig::check(
        r#"{"device":{"kind":"stdio","command":["device","--flag","a b"]}}"#,
        0,
    )
    .unwrap_or_else(|errors| panic!("stdio device: {errors:?}"));
    assert_eq!(config.device.kind, DeviceKind::Stdio);
    assert_eq!(config.device.command, ["device", "--flag", "a b"]);
    assert_eq!(config.device.url, "");

    let (config, _) = HostConfig::check(
        r#"{"device":{"kind":"stdio","command":["device"],"capture_quality":255}}"#,
        0,
    )
    .unwrap_or_else(|errors| panic!("stdio capture quality: {errors:?}"));
    assert_eq!(config.device.capture_quality, 255);

    let rejected = |text: &str| match HostConfig::check(text, 0) {
        Ok(_) => panic!("configuration should be refused: {text}"),
        Err(errors) => errors,
    };

    let missing_command = vec![ConfigError::new(
        "device.command",
        "stdio needs an executable file path",
    )];
    assert_eq!(
        rejected(r#"{"device":{"kind":"stdio","command":[]}}"#),
        missing_command
    );
    assert_eq!(
        rejected(r#"{"device":{"kind":"stdio","command":["   "]}}"#),
        missing_command
    );
    assert_eq!(
        rejected(r#"{"device":{"kind":"stdio","command":["device","a\u0000b"]}}"#),
        vec![ConfigError::new(
            "device.command",
            "a device argument contains a null character"
        )]
    );
    assert_eq!(
        rejected(
            r#"{"device":{"kind":"stdio","command":["device"],"node":"node2","adapter":"adapter.mjs","url":"about:blank","headless":false,"user_data_dir":"profile","channel":"chrome","allow_roots":["./docs"],"allow_origins":["https://example.test"],"viewport":"1024x768","device_scale_factor":1.5}}"#
        ),
        vec![
            ConfigError::new("device.adapter", "this option requires device.kind browser"),
            ConfigError::new(
                "device.allow_origins",
                "this option requires device.kind browser"
            ),
            ConfigError::new(
                "device.allow_roots",
                "this option requires device.kind browser"
            ),
            ConfigError::new("device.channel", "this option requires device.kind browser"),
            ConfigError::new(
                "device.device_scale_factor",
                "this option requires device.kind browser"
            ),
            ConfigError::new(
                "device.headless",
                "this option requires device.kind browser"
            ),
            ConfigError::new("device.node", "this option requires device.kind browser"),
            ConfigError::new("device.url", "this option requires device.kind browser"),
            ConfigError::new(
                "device.user_data_dir",
                "this option requires device.kind browser"
            ),
            ConfigError::new(
                "device.viewport",
                "this option requires device.kind browser"
            ),
        ]
    );

    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank","command":["device"]}}"#),
        vec![ConfigError::new(
            "device.command",
            "this option requires device.kind stdio"
        )]
    );
    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank","node":" "}}"#),
        vec![ConfigError::new(
            "device.node",
            "the Node.js executable must be named"
        )]
    );
    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank","adapter":" "}}"#),
        vec![ConfigError::new(
            "device.adapter",
            "the adapter script must be named"
        )]
    );
    assert_eq!(
        rejected(r#"{"device":{"url":" "}}"#),
        vec![ConfigError::new(
            "device.url",
            "the page the adapter opens must be named"
        )]
    );
    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank","capture_quality":101}}"#),
        vec![ConfigError::new(
            "device.capture_quality",
            "browser capture quality must be between 0 and 100"
        )]
    );
    let blank_setting = vec![ConfigError::new(
        "device.user_data_dir",
        "omit this option or supply a nonblank value without null characters",
    )];
    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank","user_data_dir":"  "}}"#),
        blank_setting
    );
    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank","channel":"\u0000"}}"#),
        vec![ConfigError::new(
            "device.channel",
            "omit this option or supply a nonblank value without null characters"
        )]
    );
    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank","allow_roots":["ok"," "]}}"#),
        vec![ConfigError::new(
            "device.allow_roots",
            "each entry must be nonblank and contain no null characters"
        )]
    );
    assert_eq!(
        rejected(
            r#"{"device":{"url":"about:blank","allow_origins":["https://example.test","a\u0000b"]}}"#
        ),
        vec![ConfigError::new(
            "device.allow_origins",
            "each entry must be nonblank and contain no null characters"
        )]
    );
    for viewport in ["1280", "0x720", "1280x0", "1280X720", "Native"] {
        let errors = rejected(&format!(
            r#"{{"device":{{"url":"about:blank","viewport":"{viewport}"}}}}"#
        ));
        assert_eq!(
            errors,
            vec![ConfigError::new(
                "device.viewport",
                "the viewport must be `native` or look like `1280x720` with positive sides"
            )],
            "viewport {viewport}"
        );
    }
    for scale in ["0", "-1.5"] {
        let errors = rejected(&format!(
            r#"{{"device":{{"url":"about:blank","device_scale_factor":{scale}}}}}"#
        ));
        assert_eq!(
            errors,
            vec![ConfigError::new(
                "device.device_scale_factor",
                "the device scale factor must be a positive finite number"
            )],
            "scale {scale}"
        );
    }

    assert_eq!(
        rejected(
            r#"{"device":{"url":" ","node":" ","adapter":" ","capture_quality":101,"user_data_dir":"  ","allow_roots":[" "],"viewport":"0x720","device_scale_factor":0}}"#
        ),
        vec![
            ConfigError::new("device.adapter", "the adapter script must be named"),
            ConfigError::new(
                "device.allow_roots",
                "each entry must be nonblank and contain no null characters"
            ),
            ConfigError::new(
                "device.capture_quality",
                "browser capture quality must be between 0 and 100"
            ),
            ConfigError::new(
                "device.device_scale_factor",
                "the device scale factor must be a positive finite number"
            ),
            ConfigError::new("device.node", "the Node.js executable must be named"),
            ConfigError::new("device.url", "the page the adapter opens must be named"),
            ConfigError::new(
                "device.user_data_dir",
                "omit this option or supply a nonblank value without null characters"
            ),
            ConfigError::new(
                "device.viewport",
                "the viewport must be `native` or look like `1280x720` with positive sides"
            ),
        ]
    );
}

#[test]
fn capture_change_section_validation_matches_the_documented_contract() {
    let (config, _) = HostConfig::check(r#"{"device":{"url":"about:blank"}}"#, 0)
        .unwrap_or_else(|errors| panic!("default capture change: {errors:?}"));
    let change = &config.capture.change;
    assert!(change.enabled);
    assert!(!change.voice_query_anchor);
    assert_eq!(change.sample_ms, 50);
    assert_eq!(change.timeout_ms, 500);
    assert_eq!(change.max_watchers, 16);
    assert_eq!(change.max_frame_bytes, 8 * 1024 * 1024);

    let (config, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank"},"capture":{"change":{"enabled":false,"voice_query_anchor":true,"sample_ms":1,"timeout_ms":1,"max_watchers":1,"max_frame_bytes":16}}}"#,
        0,
    )
    .unwrap_or_else(|errors| panic!("minimum capture change: {errors:?}"));
    let change = &config.capture.change;
    assert!(!change.enabled);
    assert!(change.voice_query_anchor);
    assert_eq!(change.sample_ms, 1);
    assert_eq!(change.timeout_ms, 1);
    assert_eq!(change.max_watchers, 1);
    assert_eq!(change.max_frame_bytes, 16);

    let (config, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank"},"capture":{"change":{"sample_ms":10000,"timeout_ms":60000,"max_watchers":256,"max_frame_bytes":67108864}}}"#,
        0,
    )
    .unwrap_or_else(|errors| panic!("maximum capture change: {errors:?}"));
    let change = &config.capture.change;
    assert_eq!(change.sample_ms, 10_000);
    assert_eq!(change.timeout_ms, 60_000);
    assert_eq!(change.max_watchers, 256);
    assert_eq!(change.max_frame_bytes, 64 * 1024 * 1024);

    let rejected = |text: &str| match HostConfig::check(text, 0) {
        Ok(_) => panic!("configuration should be refused: {text}"),
        Err(errors) => errors,
    };

    for sample_ms in [0, 10_001] {
        assert_eq!(
            rejected(&format!(
                r#"{{"device":{{"url":"about:blank"}},"capture":{{"change":{{"sample_ms":{sample_ms}}}}}}}"#
            )),
            vec![ConfigError::new(
                "capture.change.sample_ms",
                "must be between 1 and 10000"
            )],
            "sample_ms {sample_ms}"
        );
    }
    for timeout_ms in [0, 60_001] {
        assert_eq!(
            rejected(&format!(
                r#"{{"device":{{"url":"about:blank"}},"capture":{{"change":{{"timeout_ms":{timeout_ms}}}}}}}"#
            )),
            vec![ConfigError::new(
                "capture.change.timeout_ms",
                "must be between 1 and 60000"
            )],
            "timeout_ms {timeout_ms}"
        );
    }
    for max_watchers in [0, 257] {
        assert_eq!(
            rejected(&format!(
                r#"{{"device":{{"url":"about:blank"}},"capture":{{"change":{{"max_watchers":{max_watchers}}}}}}}"#
            )),
            vec![ConfigError::new(
                "capture.change.max_watchers",
                "must be between 1 and 256"
            )],
            "max_watchers {max_watchers}"
        );
    }
    for max_frame_bytes in [0, 15] {
        assert_eq!(
            rejected(&format!(
                r#"{{"device":{{"url":"about:blank"}},"capture":{{"change":{{"max_frame_bytes":{max_frame_bytes}}}}}}}"#
            )),
            vec![ConfigError::new(
                "capture.change.max_frame_bytes",
                "must be at least 16 bytes"
            )],
            "max_frame_bytes {max_frame_bytes}"
        );
    }

    assert_eq!(
        rejected(
            r#"{"device":{"url":"about:blank"},"capture":{"change":{"sample_ms":0,"timeout_ms":0,"max_watchers":0,"max_frame_bytes":0}}}"#
        ),
        vec![
            ConfigError::new(
                "capture.change.max_frame_bytes",
                "must be at least 16 bytes"
            ),
            ConfigError::new("capture.change.max_watchers", "must be between 1 and 256"),
            ConfigError::new("capture.change.sample_ms", "must be between 1 and 10000"),
            ConfigError::new("capture.change.timeout_ms", "must be between 1 and 60000"),
        ]
    );
}

#[test]
fn panel_section_validation_matches_the_documented_contract() {
    let (config, _) = HostConfig::check(r#"{"device":{"url":"about:blank"}}"#, 0)
        .unwrap_or_else(|errors| panic!("default panel: {errors:?}"));
    assert_eq!(config.panel.addr, "127.0.0.1");

    for addr in ["127.0.0.1", "127.0.0.2", "::1"] {
        let (config, _) = HostConfig::check(
            &format!(r#"{{"device":{{"url":"about:blank"}},"panel":{{"addr":"{addr}"}}}}"#),
            0,
        )
        .unwrap_or_else(|errors| panic!("loopback panel {addr}: {errors:?}"));
        assert_eq!(config.panel.addr, addr);
    }

    let rejected = |text: &str| match HostConfig::check(text, 0) {
        Ok(_) => panic!("configuration should be refused: {text}"),
        Err(errors) => errors,
    };

    for addr in ["0.0.0.0", "192.168.1.1", "::"] {
        assert_eq!(
            rejected(&format!(
                r#"{{"device":{{"url":"about:blank"}},"panel":{{"addr":"{addr}"}}}}"#
            )),
            vec![ConfigError::new(
                "panel.addr",
                "the panel binds loopback addresses only"
            )],
            "non-loopback panel {addr}"
        );
    }
    for addr in ["localhost", "127.0.0.1:4780"] {
        assert_eq!(
            rejected(&format!(
                r#"{{"device":{{"url":"about:blank"}},"panel":{{"addr":"{addr}"}}}}"#
            )),
            vec![ConfigError::new(
                "panel.addr",
                format!("`{addr}` is not an IP address; use `127.0.0.1` or `::1`")
            )],
            "non-IP panel {addr}"
        );
    }
}

#[test]
fn budget_model_validation_matches_the_documented_contract() {
    let (config, _) = HostConfig::check(r#"{"device":{"url":"about:blank"}}"#, 0)
        .unwrap_or_else(|errors| panic!("default budget: {errors:?}"));
    assert_eq!(config.budget.model, None);
    assert_eq!(config.budget.max_images, None);
    assert_eq!(config.budget.max_bytes, None);
    assert_eq!(config.budget.max_tokens, None);

    let (config, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank"},"budget":{"model":{"name":"custom","context":1000,"max_output":100,"default_output":10,"text":{"ascii_bytes_per_token":1.5,"wide_chars_per_token":2.0},"image":{"low_edge":64,"min_area":0,"max_area":1,"cap":10}}}}"#,
        0,
    )
    .unwrap_or_else(|errors| panic!("custom budget model: {errors:?}"));
    let limits = config
        .budget
        .model
        .as_ref()
        .unwrap_or_else(|| panic!("budget.model must parse"));
    assert_eq!(limits.name, "custom");
    assert_eq!(limits.context, 1000);
    assert_eq!(limits.max_output, 100);
    assert_eq!(limits.default_output, 10);
    assert_eq!(limits.text.ascii_bytes_per_token, 1.5);
    assert_eq!(limits.text.wide_chars_per_token, 2.0);
    assert_eq!(limits.image.low_edge, 64);
    assert_eq!(limits.image.min_area, 0);
    assert_eq!(limits.image.max_area, 1);
    assert_eq!(limits.image.cap, 10);

    let (config, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank"},"budget":{"model":{"context":1,"max_output":1,"default_output":1}}}"#,
        0,
    )
    .unwrap_or_else(|errors| panic!("minimum budget model: {errors:?}"));
    let limits = config
        .budget
        .model
        .as_ref()
        .unwrap_or_else(|| panic!("budget.model must parse"));
    assert_eq!(limits.context, 1);
    assert_eq!(limits.max_output, 1);
    assert_eq!(limits.default_output, 1);

    let rejected = |text: &str| match HostConfig::check(text, 0) {
        Ok(_) => panic!("configuration should be refused: {text}"),
        Err(errors) => errors,
    };

    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank"},"budget":{"model":{"context":0}}}"#),
        vec![ConfigError::new(
            "budget.model",
            "context must be greater than zero"
        )]
    );
    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank"},"budget":{"model":{"max_output":0}}}"#),
        vec![ConfigError::new(
            "budget.model",
            "max_output must be greater than zero"
        )]
    );
    for text in [
        r#"{"ascii_bytes_per_token":0.0}"#,
        r#"{"ascii_bytes_per_token":-1.0}"#,
        r#"{"wide_chars_per_token":0.0}"#,
        r#"{"wide_chars_per_token":-1.0}"#,
    ] {
        assert_eq!(
            rejected(&format!(
                r#"{{"device":{{"url":"about:blank"}},"budget":{{"model":{{"text":{text}}}}}}}"#
            )),
            vec![ConfigError::new(
                "budget.model",
                "text coefficients must be finite and greater than zero"
            )],
            "text {text}"
        );
    }
    for image in [
        r#"{"low_edge":0}"#,
        r#"{"cap":0}"#,
        r#"{"max_area":0}"#,
        r#"{"min_area":10,"max_area":9}"#,
    ] {
        assert_eq!(
            rejected(&format!(
                r#"{{"device":{{"url":"about:blank"}},"budget":{{"model":{{"image":{image}}}}}}}"#
            )),
            vec![ConfigError::new(
                "budget.model",
                "image rule needs low_edge > 0, cap > 0, max_area > 0 and min_area <= max_area"
            )],
            "image {image}"
        );
    }
    assert_eq!(
        rejected(
            r#"{"device":{"url":"about:blank"},"budget":{"model":{"context":0,"max_output":0,"text":{"ascii_bytes_per_token":0.0},"image":{"max_area":0}}}}"#
        ),
        vec![ConfigError::new(
            "budget.model",
            "context must be greater than zero"
        )]
    );
}
