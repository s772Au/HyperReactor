//! Optional Linux device for process tests that only need a real browser
//! session and viewport. Tests of document content and navigation use their
//! original fixtures.
use serde_json::{Value, json};

pub fn for_viewport(mut config: Value) -> Value {
    if cfg!(target_os = "linux") && std::env::var("HRT_TEST_SYSTEM_CHROMIUM").as_deref() == Ok("1")
    {
        config["device"]["channel"] = json!("system-chromium");
        config["device"]["url"] = json!("about:blank");
    }
    config
}
