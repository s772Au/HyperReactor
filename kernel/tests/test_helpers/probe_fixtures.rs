use hyperreactor_kernel::{
    Handle,
    host::{Host, config::HostConfig},
    triggers::Event,
};
use serde_json::{Value, json};

// Keep the moved items on their original lines so this extraction remains a
// pure move; both test files carried this exact compact layout.
#[rustfmt::skip]
const MANAGEMENT_VERBS: &[&str] = &["read", "write", "new", "copy", "reincarnate", "pause", "resume", "stop", "delete"];

pub fn grant_all_management(host: &mut Host, who: Handle, target: Handle) {
    for verb in MANAGEMENT_VERBS {
        host.harness_mut()
            .allow(who, target, verb)
            .unwrap_or_else(|error| panic!("allow {verb}: {error:?}"));
        host.harness_mut()
            .allow(who, target, &format!("@@{verb}"))
            .unwrap_or_else(|error| panic!("allow @@{verb}: {error:?}"));
    }
}

/// Drive one real `tg` command through a synthetic harness turn, as in
/// trigger_wiring.rs. The synthetic turn has no model stream and commits
/// nothing.
#[rustfmt::skip]
pub fn run_tg_probe(host: &mut Host, actor: Handle, channel: &str, line: &str, now: u64) -> Result<Value, String> {
    let mut turn = host
        .harness_mut()
        .kernel_mut()
        .trigger(actor, Event::ExternalChannel { channel: channel.to_owned() }, now, || true)
        .ok_or_else(|| "kernel trigger refused the probe actor round".to_owned())?;
    let out = host.harness_mut().tg(&mut turn, line, now).map_err(|error| format!("{error:?}"));
    let kernel = host.harness_mut().kernel_mut();
    if let Ok(stream) = kernel.open_stream(turn, now) {
        let _ = kernel.close_stream(stream, now);
        if let Ok(Some(mut collected)) = kernel.collect_stream(stream, &mut hyperreactor_kernel::timing::Window::new(1)) {
            kernel.commit_branch(&mut collected, vec![json!({"role": "assistant", "content": "done"})]);
            kernel.fail(collected);
        }
    }
    out
}

/// Give every test document a device page, as the host requires, then parse it.
pub fn parse_doc(mut doc: Value) -> HostConfig {
    if doc.get("device").is_none() {
        doc["device"] = json!({"url": "page.html"});
    }
    HostConfig::from_json_str(&doc.to_string()).expect("the document parses")
}
