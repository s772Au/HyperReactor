//! Offline HostConfig regression for the three protected DeepSeek routes.
//!
//! A Host has one primary model plus trusted `model_routes`. Each route keeps
//! only an environment-variable name and the complete Responses endpoint. No
//! key value is present in this fixture or test. The trigger declarations prove
//! that inference.provider selects the intended route before a transport is
//! built.

use hyperreactor_kernel::{
    host::config::{HostConfig, KeySource, ResolvedModel},
    transport::{ModelRequest, build_body},
};
use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/collaboration-host-config.json"))
        .expect("collaboration host config is valid JSON")
}

#[test]
fn three_routes_resolve_to_bounded_keyless_http_endpoints() {
    let config = HostConfig::from_json_str(&fixture().to_string()).expect("fixture parses");
    let resolved = config.resolve(0).expect("fixture resolves");

    let primary = resolved.model.as_ref().expect("primary route exists");
    assert_http_route(primary, "opendesign-amr", "HRT_DEEPSEEK_GO_1");
    assert_eq!(resolved.model_routes.len(), 2);
    assert_http_route(
        &resolved.model_routes[0].0,
        "opendesign-amr-go-2",
        "HRT_DEEPSEEK_GO_2",
    );
    assert_http_route(
        &resolved.model_routes[1].0,
        "opendesign-amr-pro",
        "HRT_DEEPSEEK_PRO",
    );
    assert_eq!(
        resolved.model_routes[0].1,
        hyperreactor_kernel::transport::ModelCapabilities {
            text: true,
            image: false,
            video: false,
            audio: false,
        }
    );

    let providers: Vec<_> = resolved
        .triggers
        .iter()
        .map(|trigger| trigger.config.inference.provider.as_deref())
        .collect();
    assert_eq!(
        providers,
        vec![
            Some("opendesign-amr"),
            Some("opendesign-amr-go-2"),
            Some("opendesign-amr-pro")
        ],
        "each Trigger selects its declared trusted route"
    );
}

fn assert_http_route(route: &ResolvedModel, provider_name: &str, key_env: &str) {
    let ResolvedModel::Http {
        provider,
        model,
        key: KeySource::Env(name),
        ..
    } = route
    else {
        panic!("expected an HTTP route with an environment key source");
    };
    assert_eq!(provider.name, provider_name);
    assert_eq!(
        provider.endpoint,
        "https://amr-link.open-design.ai/v1/responses"
    );
    assert_eq!(model, "deepseek-v4.1-flash-eco-1214");
    assert_eq!(name, key_env);

    let body = build_body(
        provider,
        &ModelRequest::text(model, provider_name, "offline route fixture"),
    )
    .expect("the configured endpoint accepts the offline text request");
    assert_eq!(body["model"], "deepseek-v4.1-flash-eco-1214");
    assert_eq!(body["stream"], true);
    assert!(
        body.get("tools").is_none(),
        "read-only route has no active tools"
    );
}
