use hyperreactor_kernel::{harness::schema, inference::Protocol, prompt::CachePoint};
use serde_json::json;
use std::sync::Arc;

pub fn point(tag: &str) -> Arc<CachePoint> {
    CachePoint::committed(
        vec![json!({"role": "system", "content": tag})],
        vec![schema()],
        Protocol::Functions,
    )
    .expect("a committed prefix")
}
