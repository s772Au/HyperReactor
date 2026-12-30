//! Regression for maint/contract-audit-20261230: the suffix truncation budget
//! must never drop a pinned block. `SuffixBlock::pinned` documents that a
//! pinned block is never dropped by the budget; the truncation loop used to
//! fall back to index 0 when every remaining block was pinned.

use hyperreactor_kernel::{
    budget::ModelLimits,
    request_cache::{AssemblyError, DegradeRules, Parts, SuffixBlock, assemble},
};
use serde_json::json;

const READER: u32 = 1;

fn limits() -> ModelLimits {
    // Reserve almost nothing for output so a small window only separates a
    // large text block from a tiny one.
    ModelLimits::deepseek()
        .with_overrides(&json!({ "context": 50 }))
        .expect("a context override")
}

fn parts<'a>(limits: &'a ModelLimits) -> Parts<'a> {
    Parts::new("deepseek-flash", limits, READER).with_max_output(1)
}

#[test]
fn suffix_truncation_never_drops_a_pinned_block() {
    let limits = limits();
    let big = "x".repeat(2000);
    let small = "ok";
    // The oldest block is pinned and far too large for the window. A second
    // pinned block stays; the old code dropped `big` and returned Ok.
    let pinned = [
        SuffixBlock::Text { text: &big, pinned: true },
        SuffixBlock::Text { text: small, pinned: true },
    ];
    let rules = DegradeRules::truncating();
    let request = parts(&limits).with_rules(rules);
    match assemble(&request, &pinned) {
        Err(AssemblyError::OverBudget { .. }) => {}
        other => panic!("pinned blocks must not be truncated into a fit: {other:?}"),
    }

    // The same suffix unpinned is still truncated to its last block, keeping
    // the existing degradation report.
    let unpinned = [
        SuffixBlock::Text { text: &big, pinned: false },
        SuffixBlock::Text { text: small, pinned: false },
    ];
    let assembled = assemble(&request, &unpinned).expect("the unpinned suffix fits");
    assert!(assembled.degraded);
    assert_eq!(assembled.suffix_blocks, 1);
    assert!(assembled.body_str().contains(small));
    assert!(!assembled.body_str().contains("xxxx"));
    assert!(assembled.degradations[0].reason().contains("suffix lost 1"));
}
