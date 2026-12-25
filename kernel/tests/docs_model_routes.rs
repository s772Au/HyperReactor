//! Documentation regression for the formal multi-route / capability wiring.
//!
//! HOST-LLM and TRANSPORT are public statements about what the host and
//! `hr-host` actually build.  They drifted once: the router had been wired
//! through `HostConfig.model_routes` / `prepare_models`, while the docs still
//! called multi-endpoint configuration and hr-host injection unimplemented.
//! These checks lock the corrected claims to the formal API and keep the
//! vendor-native audio/video and real-provider boundaries explicit.

use hyperreactor_kernel::host::config::HostConfig;
use hyperreactor_kernel::transport::ModelCapabilities;
use serde_json::json;

fn read_doc(name: &str) -> String {
    let path = format!("{}/../docs/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("cannot read {path}: {error}"))
}

fn contains(doc: &str, needle: &str, what: &str) {
    assert!(doc.contains(needle), "{what} must state: {needle:?}");
}

fn rejects(doc: &str, stale: &str, what: &str) {
    assert!(!doc.contains(stale), "{what} still carries the stale claim: {stale:?}");
}

#[test]
fn documented_multi_route_support_matches_the_formal_host_config_and_keeps_native_boundaries() {
    let host_llm = read_doc("HOST-LLM.md");
    let transport = read_doc("TRANSPORT.md");

    // The old statements contradicted config.rs, the transport router and
    // hr-host::prepare_models. They must not return in either public doc.
    for (doc, stale, what) in [
        (&host_llm, "多端点配置文件未展开", "HOST-LLM.md"),
        (&host_llm, "hr-host` 单传输入口未接 `ModelRouter`", "HOST-LLM.md"),
        (&host_llm, "`HostConfig.model` 仍是单模型配置节", "HOST-LLM.md"),
        (&host_llm, "宿主配置其他能力字段未作扩展", "HOST-LLM.md"),
        (&host_llm, "`HttpTransport` 与脚本化测试替身没有配置式能力声明", "HOST-LLM.md"),
        (&transport, "仅通过 `HostDeps.model` 注入", "TRANSPORT.md"),
        (&transport, "仍是单端点，没有多端点 JSON 或能力声明配置字段", "TRANSPORT.md"),
        (&transport, "`HttpTransport` 未声明能力，沿用旧默认", "TRANSPORT.md"),
    ] {
        rejects(doc, stale, what);
    }

    // Accurate claims in HOST-LLM: formal config, capability fields/defaults,
    // hr-host prepare_models wiring, and the formal-process test that proves
    // the supported text multi-endpoint path.
    for (needle, what) in [
        ("`HostConfig.model_routes` 是顶层数组", "HOST-LLM formal config"),
        ("每项包含与 `model` 同形的脚本或 HTTP 端点 `model` 及可选 `capabilities`", "HOST-LLM route shape"),
        ("`model_routes[].capabilities`", "HOST-LLM capability config"),
        ("缺省 true/true/true/false；主模型路由固定用 legacy 能力", "HOST-LLM capability defaults and primary route"),
        ("`prepare_models` 在存在附加路由时用主端点（legacy 能力）加各附加端点构建 `ModelRouter`", "HOST-LLM prepare_models wiring"),
        ("没有附加路由时仍直接构建单端点传输", "HOST-LLM single-transport fallback"),
        ("kernel/tests/host_process.rs::registered_model_routes_dispatch_to_independent_scripts_and_reject_unknown_pairs", "HOST-LLM hr-host regression reference"),
        ("让两个独立脚本端点分别收到各自 Trigger 的文本请求", "HOST-LLM tested text multi-endpoint scope"),
        ("**没有**真实供应商 HTTP 多端点联网实测，也没有供应商原生音频/视频协议实测", "HOST-LLM untested provider/native boundary"),
        ("真实供应商的原生音频格式未验证", "HOST-LLM native audio boundary"),
        ("供应商原生视频输入格式未验证", "HOST-LLM native video boundary"),
    ] {
        contains(&host_llm, needle, what);
    }

    // Accurate claims in TRANSPORT: the router is no longer HostDeps-only,
    // and capability declarations live on config-built routes, not HttpTransport.
    for (needle, what) in [
        ("`HostConfig.model_routes` 已提供附加端点 JSON", "TRANSPORT formal endpoint config"),
        ("`hr-host::prepare_models` 在 `model_routes` 非空时把主模型（legacy 能力，模型/effort 白名单固定为已注册对）与附加路由装配为 `ModelRouter`", "TRANSPORT hr-host router wiring"),
        ("`HttpTransport` 自身不声明能力", "TRANSPORT transport capability boundary"),
        ("经 `ModelRouter` 配置时能力来自 `ModelRoute.capabilities`", "TRANSPORT configured route capability source"),
        ("无声明或单端点传输仍沿用 `ModelCapabilities::legacy()`", "TRANSPORT legacy fallback"),
        ("配置声明只参与宿主的能力协商，不检查供应商真实协议", "TRANSPORT declaration scope"),
    ] {
        contains(&transport, needle, what);
    }

    // The documented capabilities are the formal type's defaults, and the
    // documented route fields really survive HostConfig parse + resolve.
    assert_eq!(ModelCapabilities::default(), ModelCapabilities::legacy());
    assert_eq!(
        ModelCapabilities::default(),
        ModelCapabilities { text: true, image: true, video: true, audio: false }
    );
    let primary = json!({
        "kind": "script", "path": "unused-primary.json", "provider": "primary", "model": "primary"
    });
    let explicit = json!({
        "kind": "script", "path": "unused-fast.json", "provider": "local", "model": "fast"
    });
    let defaulted = json!({
        "kind": "script", "path": "unused-default.json", "provider": "other", "model": "default"
    });
    let document = json!({
        "device": {"url": "page.html"},
        "model": primary,
        "model_routes": [
            {"model": explicit, "capabilities": {"image": false, "video": false}},
            {"model": defaulted}
        ]
    });
    let config = HostConfig::from_json_str(&document.to_string())
        .expect("the documented model_routes JSON parses through the formal HostConfig parser");
    let resolved = config.resolve(0).expect("the documented model_routes JSON resolves");
    assert_eq!(resolved.model_routes.len(), 2, "primary plus two additional routes");
    assert_eq!(
        resolved.model_routes[0].1,
        ModelCapabilities { text: true, image: false, video: false, audio: false },
        "the CONFIG.md example's capabilities reach Resolved.model_routes"
    );
    assert_eq!(
        resolved.model_routes[1].1,
        ModelCapabilities::legacy(),
        "an omitted capabilities object uses the documented legacy defaults"
    );

    // The documented uniqueness / default-model requirements are enforced by
    // the formal resolver, not just prose.
    let mut duplicate = document.clone();
    duplicate["model_routes"][1]["model"] = primary.clone();
    let duplicate = HostConfig::from_json_str(&duplicate.to_string()).expect("duplicate parses");
    let errors = duplicate.resolve(0).expect_err("a duplicate provider/model pair is refused");
    assert!(
        errors.iter().any(|error| error.message.contains("duplicate provider and model")),
        "the duplicate-pair refusal is documented: {errors:?}"
    );

    let without_primary = json!({
        "device": {"url": "page.html"},
        "model_routes": [{"model": explicit}]
    });
    let without_primary = HostConfig::from_json_str(&without_primary.to_string())
        .expect("a document without the default model parses");
    let errors = without_primary.resolve(0).expect_err("additional routes require the default model");
    assert!(
        errors.iter().any(|error| error.message.contains("additional routes require a default model")),
        "the default-model requirement is enforced: {errors:?}"
    );
}
