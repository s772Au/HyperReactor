//! Bounds for the documented `model` and `model_routes` configuration
//! contract, exercised through the public `HostConfig::check` entry point.

#[test]
fn http_model_validation_pins_provider_endpoint_and_key_source_bounds() {
    use hyperreactor_kernel::host::config::{
        ConfigError, HostConfig, KeySource, RESERVED_ENV, ResolvedModel,
    };
    use hyperreactor_kernel::transport::ProviderConfig;
    use serde_json::{Value, json};

    let check = |model: Value| match HostConfig::check(
        &json!({"device": {"url": "about:blank"}, "model": model}).to_string(),
        0,
    ) {
        Ok((_, resolved)) => resolved,
        Err(errors) => panic!("model should be accepted: {errors:?}"),
    };
    let errors = |model: Value| match HostConfig::check(
        &json!({"device": {"url": "about:blank"}, "model": model}).to_string(),
        0,
    ) {
        Ok(_) => panic!("model should be refused"),
        Err(errors) => errors,
    };

    let resolved = check(json!({
        "kind": "http",
        "provider": "deepseek-official",
        "model": "deepseek-chat",
        "key_env": "HRT_MODEL_KEY",
        "effort": "high",
        "max_output": 1,
        "target_ttfa_ms": 1
    }));
    let Some(ResolvedModel::Http {
        provider,
        model,
        key,
        effort,
        max_output,
        target_ttfa_ms,
    }) = resolved.model
    else {
        panic!("expected an HTTP model");
    };
    assert_eq!(provider, ProviderConfig::deepseek_official());
    assert_eq!(model, "deepseek-chat");
    assert_eq!(key, KeySource::Env("HRT_MODEL_KEY".to_owned()));
    assert_eq!(effort.map(|effort| effort.as_str()), Some("high"));
    assert_eq!(max_output, Some(1));
    assert_eq!(target_ttfa_ms, Some(1));

    let resolved = check(json!({
        "kind": "http",
        "provider": "deepseek-official",
        "model": "deepseek-chat",
        "base_url": "https://gateway.example.test/v1/responses",
        "send_tools": false,
        "key_file": "keys/deepseek.key"
    }));
    let Some(ResolvedModel::Http {
        provider,
        key,
        effort,
        max_output,
        target_ttfa_ms,
        ..
    }) = resolved.model
    else {
        panic!("expected an HTTP model");
    };
    let mut expected = ProviderConfig::deepseek_official();
    expected.endpoint = "https://gateway.example.test/v1/responses".to_owned();
    expected.send_tools = false;
    assert_eq!(provider, expected);
    assert_eq!(key, KeySource::File("keys/deepseek.key".to_owned()));
    assert_eq!(effort, None);
    assert_eq!(max_output, None);
    assert_eq!(target_ttfa_ms, None);

    for model in [
        "minimax-m4",
        "deepseek-v4.1-flash",
        "deepseek-v4.1-flash-eco-1214",
    ] {
        let resolved = check(json!({
            "kind": "http",
            "provider": "opendesign-amr",
            "model": model,
            "key_env": "HRT_MODEL_KEY"
        }));
        let Some(ResolvedModel::Http {
            provider,
            model: served,
            ..
        }) = resolved.model
        else {
            panic!("expected an HTTP model");
        };
        assert_eq!(provider, ProviderConfig::opendesign_amr());
        assert_eq!(served, model);
    }

    let resolved = check(json!({
        "kind": "http",
        "provider": "custom",
        "model": "m",
        "base_url": "https://example.test/v1/responses",
        "key_env": "HRT_MODEL_KEY"
    }));
    let Some(ResolvedModel::Http { provider, key, .. }) = resolved.model else {
        panic!("expected an HTTP model");
    };
    assert_eq!(provider.name, "custom");
    assert_eq!(provider.endpoint, "https://example.test/v1/responses");
    assert!(provider.send_tools);
    assert_eq!(provider.models, None);
    assert_eq!(key, KeySource::Env("HRT_MODEL_KEY".to_owned()));

    let resolved = check(json!({
        "kind": "http",
        "provider": "custom",
        "model": "m",
        "base_url": "https://example.test/v1/responses",
        "send_tools": false,
        "key_file": "key.txt"
    }));
    let Some(ResolvedModel::Http { provider, key, .. }) = resolved.model else {
        panic!("expected an HTTP model");
    };
    assert!(!provider.send_tools);
    assert_eq!(key, KeySource::File("key.txt".to_owned()));

    for base_url in [
        "http://127.0.0.1:8080/v1/responses",
        "http://localhost:8080/v1",
        "http://[::1]:8080/v1",
        "HTTPS://example.test/v1/responses",
    ] {
        let resolved = check(json!({
            "kind": "http",
            "provider": "custom",
            "model": "m",
            "base_url": base_url,
            "key_env": "HRT_MODEL_KEY"
        }));
        let Some(ResolvedModel::Http { provider, .. }) = resolved.model else {
            panic!("expected an HTTP model for {base_url}");
        };
        assert_eq!(provider.endpoint, base_url, "{base_url}");
    }

    assert_eq!(
        errors(json!({
            "kind": "http",
            "provider": "",
            "model": "m",
            "base_url": "https://example.test/v1/responses",
            "key_env": "HRT_MODEL_KEY"
        })),
        [ConfigError::new(
            "model.provider",
            "the provider must be named"
        )]
    );
    assert_eq!(
        errors(json!({
            "kind": "http",
            "provider": "deepseek-official",
            "model": "   ",
            "key_env": "HRT_MODEL_KEY"
        })),
        [ConfigError::new("model.model", "the model must be named")]
    );
    assert_eq!(
        errors(json!({
            "kind": "http",
            "provider": "",
            "model": "",
            "key_env": "HRT_MODEL_KEY"
        })),
        [
            ConfigError::new("model.model", "the model must be named"),
            ConfigError::new("model.provider", "the provider must be named"),
            ConfigError::new(
                "model.provider",
                "unknown provider ``; known providers are `deepseek-official` and `opendesign-amr`, a custom provider needs `base_url`"
            )
        ]
    );
    assert_eq!(
        errors(json!({
            "kind": "http",
            "provider": "elsewhere",
            "model": "m",
            "key_env": "HRT_MODEL_KEY"
        })),
        [ConfigError::new(
            "model.provider",
            "unknown provider `elsewhere`; known providers are `deepseek-official` and `opendesign-amr`, a custom provider needs `base_url`"
        )]
    );
    assert_eq!(
        errors(json!({
            "kind": "http",
            "provider": "opendesign-amr",
            "model": "gpt-x",
            "key_env": "HRT_MODEL_KEY"
        })),
        [ConfigError::new(
            "model.model",
            "model `gpt-x` is not served by provider `opendesign-amr` (serves: minimax-m4, deepseek-v4.1-flash, deepseek-v4.1-flash-eco-1214)"
        )]
    );
    assert_eq!(
        errors(json!({
            "kind": "http",
            "provider": "deepseek-official",
            "model": "deepseek-chat",
            "key_env": "HRT_MODEL_KEY",
            "key_file": "key.txt"
        })),
        [ConfigError::new(
            "model.key_env",
            "give exactly one key source: `key_env` or `key_file`"
        )]
    );
    assert_eq!(
        errors(json!({
            "kind": "http",
            "provider": "deepseek-official",
            "model": "deepseek-chat"
        })),
        [ConfigError::new(
            "model.key_env",
            "no key source: set `key_env` (an environment variable name) or `key_file` (a path)"
        )]
    );
    for name in ["", "A=B", "A B", "A\tB", "A\nB", "A\u{0001}B", "A\0B"] {
        assert_eq!(
            errors(json!({
                "kind": "http",
                "provider": "deepseek-official",
                "model": "deepseek-chat",
                "key_env": name
            })),
            [ConfigError::new(
                "model.key_env",
                "an environment variable name must be non-empty and carry no whitespace, `=` or control character"
            )],
            "{name:?}"
        );
    }
    for name in RESERVED_ENV {
        for probe in [name.to_string(), name.to_ascii_lowercase()] {
            assert_eq!(
                errors(json!({
                    "kind": "http",
                    "provider": "deepseek-official",
                    "model": "deepseek-chat",
                    "key_env": &probe
                })),
                [ConfigError::new(
                    "model.key_env",
                    format!(
                        "`{probe}` is a system variable the host and its children need; name a variable of your own"
                    )
                )],
                "{probe}"
            );
        }
    }
    for name in ["HRT_MODEL_KEY", "PathFinder", "HOME_KEY", "PATH_EXTRA"] {
        let resolved = check(json!({
            "kind": "http",
            "provider": "deepseek-official",
            "model": "deepseek-chat",
            "key_env": name
        }));
        let Some(ResolvedModel::Http { key, .. }) = resolved.model else {
            panic!("expected an HTTP model for {name}");
        };
        assert_eq!(key, KeySource::Env(name.to_owned()), "{name}");
    }
    for path in ["", "   ", "\t\n"] {
        assert_eq!(
            errors(json!({
                "kind": "http",
                "provider": "deepseek-official",
                "model": "deepseek-chat",
                "key_file": path
            })),
            [ConfigError::new(
                "model.key_file",
                "the key file path must be non-empty"
            )],
            "{path:?}"
        );
    }
    assert_eq!(
        errors(json!({
            "kind": "http",
            "provider": "deepseek-official",
            "model": "deepseek-chat",
            "key_env": "HRT_MODEL_KEY",
            "max_output": 0
        })),
        [ConfigError::new("model.max_output", "must be at least 1")]
    );
    assert_eq!(
        errors(json!({
            "kind": "http",
            "provider": "deepseek-official",
            "model": "deepseek-chat",
            "key_env": "HRT_MODEL_KEY",
            "target_ttfa_ms": 0
        })),
        [ConfigError::new(
            "model.target_ttfa_ms",
            "must be at least 1"
        )]
    );
    for (base_url, message) in [
        ("", "malformed URL: empty"),
        ("example.test/v1", "malformed URL: no scheme"),
        ("1http://example.test/v1", "malformed URL: invalid scheme"),
        ("https:example.test/v1", "the URL has no host"),
        (
            "https://user:pw@example.test/v1",
            "the URL must not carry userinfo",
        ),
        (
            "http://example.test/v1",
            "plain http is only allowed for loopback addresses",
        ),
        (
            "ftp://example.test/v1",
            "unsupported scheme `ftp`; use https",
        ),
        (
            "FTP://example.test/v1",
            "unsupported scheme `ftp`; use https",
        ),
    ] {
        assert_eq!(
            errors(json!({
                "kind": "http",
                "provider": "custom",
                "model": "m",
                "base_url": base_url,
                "key_env": "HRT_MODEL_KEY"
            })),
            [ConfigError::new("model.base_url", message)],
            "{base_url:?}"
        );
    }
    assert_eq!(
        errors(json!({
            "kind": "http",
            "provider": "opendesign-amr",
            "model": "missing-model",
            "key_env": "HRT_MODEL_KEY",
            "key_file": "key.txt",
            "max_output": 0,
            "target_ttfa_ms": 0
        })),
        [
            ConfigError::new(
                "model.key_env",
                "give exactly one key source: `key_env` or `key_file`"
            ),
            ConfigError::new("model.max_output", "must be at least 1"),
            ConfigError::new(
                "model.model",
                "model `missing-model` is not served by provider `opendesign-amr` (serves: minimax-m4, deepseek-v4.1-flash, deepseek-v4.1-flash-eco-1214)"
            ),
            ConfigError::new("model.target_ttfa_ms", "must be at least 1")
        ]
    );
}

#[test]
fn script_model_validation_pins_path_and_default_names() {
    use hyperreactor_kernel::host::config::{ConfigError, HostConfig, ResolvedModel};
    use serde_json::{Value, json};

    let check = |model: Value| match HostConfig::check(
        &json!({"device": {"url": "about:blank"}, "model": model}).to_string(),
        0,
    ) {
        Ok((_, resolved)) => resolved,
        Err(errors) => panic!("script model should be accepted: {errors:?}"),
    };
    let errors = |model: Value| match HostConfig::check(
        &json!({"device": {"url": "about:blank"}, "model": model}).to_string(),
        0,
    ) {
        Ok(_) => panic!("script model should be refused"),
        Err(errors) => errors,
    };

    let resolved = check(json!({"kind": "script", "path": "scripts/model-script.json"}));
    let Some(ResolvedModel::Script {
        path,
        model,
        provider,
    }) = resolved.model
    else {
        panic!("expected a script model");
    };
    assert_eq!(path, "scripts/model-script.json");
    assert_eq!(model, "scripted");
    assert_eq!(provider, "scripted");

    let resolved = check(json!({
        "kind": "script",
        "path": "scripts/fast.json",
        "provider": "local",
        "model": "fast"
    }));
    let Some(ResolvedModel::Script {
        path,
        model,
        provider,
    }) = resolved.model
    else {
        panic!("expected a script model");
    };
    assert_eq!(path, "scripts/fast.json");
    assert_eq!(model, "fast");
    assert_eq!(provider, "local");

    let resolved = check(json!({
        "kind": "script",
        "path": "scripts/empty.json",
        "provider": "",
        "model": ""
    }));
    let Some(ResolvedModel::Script {
        model, provider, ..
    }) = resolved.model
    else {
        panic!("expected a script model");
    };
    assert_eq!(model, "scripted");
    assert_eq!(provider, "scripted");

    for path in ["", "   ", "\t\n"] {
        assert_eq!(
            errors(json!({"kind": "script", "path": path})),
            [ConfigError::new(
                "model.path",
                "the script file must be named"
            )],
            "{path:?}"
        );
    }
}

#[test]
fn model_routes_validation_pins_prefixes_duplicates_and_capabilities() {
    use hyperreactor_kernel::host::config::{ConfigError, HostConfig, KeySource, ResolvedModel};
    use hyperreactor_kernel::transport::ModelCapabilities;
    use serde_json::{Value, json};

    let accept = |document: Value| match HostConfig::check(&document.to_string(), 0) {
        Ok((_, resolved)) => resolved,
        Err(errors) => panic!("document should be accepted: {errors:?}"),
    };
    let refuse = |document: Value| match HostConfig::check(&document.to_string(), 0) {
        Ok(_) => panic!("document should be refused"),
        Err(errors) => errors,
    };

    let resolved = accept(json!({
        "device": {"url": "about:blank"},
        "model": {
            "kind": "http",
            "provider": "deepseek-official",
            "model": "deepseek-chat",
            "key_env": "HRT_MODEL_KEY"
        },
        "model_routes": [
            {"model": {"kind": "script", "path": "scripts/local.json", "provider": "local", "model": "fast"}},
            {
                "model": {"kind": "script", "path": "scripts/audio.json", "provider": "voice", "model": "audio"},
                "capabilities": {"text": true, "image": false, "video": false, "audio": true}
            },
            {
                "model": {
                    "kind": "http",
                    "provider": "gateway",
                    "model": "m",
                    "base_url": "https://gateway.example.test/v1/responses",
                    "key_file": "keys/gateway.key",
                    "send_tools": false,
                    "max_output": 300,
                    "target_ttfa_ms": 250
                },
                "capabilities": {"text": true, "image": true, "video": false, "audio": false}
            }
        ]
    }));
    assert!(matches!(resolved.model, Some(ResolvedModel::Http { .. })));
    assert_eq!(resolved.model_routes.len(), 3);
    let ResolvedModel::Script {
        path,
        model,
        provider,
    } = &resolved.model_routes[0].0
    else {
        panic!("expected a script route");
    };
    assert_eq!(path, "scripts/local.json");
    assert_eq!(model, "fast");
    assert_eq!(provider, "local");
    assert_eq!(resolved.model_routes[0].1, ModelCapabilities::default());
    assert_eq!(resolved.model_routes[0].1, ModelCapabilities::legacy());
    assert!(resolved.model_routes[0].1.text);
    assert!(resolved.model_routes[0].1.image);
    assert!(resolved.model_routes[0].1.video);
    assert!(!resolved.model_routes[0].1.audio);
    assert_eq!(
        resolved.model_routes[1].1,
        ModelCapabilities {
            text: true,
            image: false,
            video: false,
            audio: true
        }
    );
    let ResolvedModel::Http {
        provider,
        model,
        key,
        effort,
        max_output,
        target_ttfa_ms,
    } = &resolved.model_routes[2].0
    else {
        panic!("expected an HTTP route");
    };
    assert_eq!(provider.name, "gateway");
    assert_eq!(
        provider.endpoint,
        "https://gateway.example.test/v1/responses"
    );
    assert!(!provider.send_tools);
    assert_eq!(model, "m");
    assert_eq!(key, &KeySource::File("keys/gateway.key".to_owned()));
    assert!(effort.is_none());
    assert_eq!(max_output, &Some(300));
    assert_eq!(target_ttfa_ms, &Some(250));
    assert_eq!(
        resolved.model_routes[2].1,
        ModelCapabilities {
            text: true,
            image: true,
            video: false,
            audio: false
        }
    );

    assert_eq!(
        refuse(json!({
            "device": {"url": "about:blank"},
            "model": null,
            "model_routes": [{"model": {"kind": "script", "path": "scripts/local.json"}}]
        })),
        [ConfigError::new(
            "model_routes",
            "additional routes require a default model"
        )]
    );
    assert_eq!(
        refuse(json!({
            "device": {"url": "about:blank"},
            "model": null,
            "model_routes": [{"model": {"kind": "http", "provider": "elsewhere", "model": "m"}}]
        })),
        [
            ConfigError::new("model_routes", "additional routes require a default model"),
            ConfigError::new(
                "model_routes[0].model.key_env",
                "no key source: set `key_env` (an environment variable name) or `key_file` (a path)"
            ),
            ConfigError::new(
                "model_routes[0].model.provider",
                "unknown provider `elsewhere`; known providers are `deepseek-official` and `opendesign-amr`, a custom provider needs `base_url`"
            )
        ]
    );
    assert_eq!(
        refuse(json!({
            "device": {"url": "about:blank"},
            "model": {
                "kind": "http",
                "provider": "opendesign-amr",
                "model": "minimax-m4",
                "key_env": "PRIMARY_KEY"
            },
            "model_routes": [{"model": {
                "kind": "http",
                "provider": "opendesign-amr",
                "model": "minimax-m4",
                "key_env": "ROUTE_KEY"
            }}]
        })),
        [ConfigError::new(
            "model_routes[0]",
            "duplicate provider and model"
        )]
    );
    assert_eq!(
        refuse(json!({
            "device": {"url": "about:blank"},
            "model": {
                "kind": "script",
                "path": "scripts/default.json",
                "provider": "primary",
                "model": "main"
            },
            "model_routes": [
                {"model": {"kind": "script", "path": "scripts/a.json", "provider": "local", "model": "fast"}},
                {"model": {"kind": "script", "path": "scripts/b.json", "provider": "local", "model": "fast"}}
            ]
        })),
        [ConfigError::new(
            "model_routes[1]",
            "duplicate provider and model"
        )]
    );
    assert_eq!(
        refuse(json!({
            "device": {"url": "about:blank"},
            "model": {
                "kind": "script",
                "path": "scripts/default.json",
                "provider": "primary",
                "model": "main"
            },
            "model_routes": [{"model": {
                "kind": "http",
                "provider": "elsewhere",
                "model": "m",
                "max_output": 0
            }}]
        })),
        [
            ConfigError::new(
                "model_routes[0].model.key_env",
                "no key source: set `key_env` (an environment variable name) or `key_file` (a path)"
            ),
            ConfigError::new("model_routes[0].model.max_output", "must be at least 1"),
            ConfigError::new(
                "model_routes[0].model.provider",
                "unknown provider `elsewhere`; known providers are `deepseek-official` and `opendesign-amr`, a custom provider needs `base_url`"
            )
        ]
    );
    assert_eq!(
        refuse(json!({
            "device": {"url": "about:blank"},
            "model": {"kind": "script", "path": "scripts/default.json"},
            "model_routes": [{"model": {"kind": "script", "path": ""}}]
        })),
        [
            ConfigError::new("model_routes[0]", "duplicate provider and model"),
            ConfigError::new(
                "model_routes[0].model.path",
                "the script file must be named"
            )
        ]
    );
}
