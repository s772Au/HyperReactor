//! T-B1: context budget estimation, compaction planning and archive expiry.
//! Every expected number below is computed by hand from the formulas in
//! `docs/BUDGET.md`; the comments show the arithmetic.

use hyperreactor_kernel::budget::*;
use serde_json::{Value, json};
use std::collections::HashMap;

fn ascii(n: usize) -> String {
    "a".repeat(n)
}

fn one_segment(items: Vec<Item>) -> RequestShape {
    RequestShape {
        path: vec![Segment::new(1, items)],
        ..RequestShape::default()
    }
}

fn deepseek_with(context: u64) -> ModelLimits {
    ModelLimits::deepseek()
        .with_overrides(&json!({ "context": context }))
        .unwrap()
}

#[test]
fn text_tokens_follow_the_documented_formula() {
    let model = ModelLimits::deepseek();
    let report = estimate(
        &RequestShape {
            path: vec![Segment::new(1, vec![Item::text(Role::User, ascii(1000))])],
            max_output: Some(64),
            ..RequestShape::default()
        },
        &model,
    );
    // ceil(1000 / 3.5) = 286; item envelope 4 + 2; request framing 4.
    assert_eq!(report.items[0].text_tokens, 286);
    assert_eq!(report.items[0].parts, 1);
    assert_eq!(report.items[0].tokens, 292);
    assert_eq!(report.items[0].segment, 0);
    assert_eq!(report.text_tokens, 286);
    assert_eq!(report.image_tokens, 0);
    assert_eq!(report.tool_tokens, 0);
    assert_eq!(report.overhead_tokens, 10);
    assert_eq!(report.input_tokens, 296);
    assert_eq!(report.reserved_output, 64);
    assert_eq!(report.total_tokens, 360);
    assert_eq!(report.limit, 1_000_000);
    assert_eq!(report.over_tokens, 0);
    assert!(report.fits);
    assert!(report.notes.is_empty());
    assert_eq!(
        report.sections.iter().map(|s| s.tokens).sum::<u64>(),
        report.total_tokens
    );
    assert_eq!(report.section(SectionKind::Framing), 4);
    assert_eq!(report.section(SectionKind::Prefix), 0);
    assert_eq!(report.section(SectionKind::Branch), 292);
    assert_eq!(report.section(SectionKind::OutputReserve), 64);
    assert_eq!(report.segments[0].tokens, 292);
    assert_eq!(report.segments[0].items, 1);

    // An empty string costs nothing; exact quotients do not round up.
    let rule = model.text;
    assert_eq!(rule.text_tokens(""), 0);
    assert_eq!(rule.text_tokens(&ascii(7)), 2);
    assert_eq!(rule.text_tokens(&ascii(70)), 20);
    assert_eq!(rule.text_tokens(&ascii(71)), 21);

    // Wide characters count as scalars, not as UTF-8 bytes.
    assert_eq!(TextRule::split(&"字".repeat(300)), (0, 300));
    assert_eq!(rule.text_tokens(&"字".repeat(300)), 300);
    assert_eq!(TextRule::split(&"ab字".repeat(100)), (200, 100));
    // 200 / 3.5 + 100 / 1.0 = 157.14 -> 158
    assert_eq!(rule.text_tokens(&"ab字".repeat(100)), 158);

    // The injected blocks form one trailing message.
    let suffix = estimate(
        &RequestShape {
            suffix: vec![
                Part::text(ascii(100)),
                Part::image(1024, 1024, Detail::High),
            ],
            max_output: Some(0),
            ..RequestShape::default()
        },
        &model,
    );
    // 4 framing + 4 message + (29 + 2) text + (636 + 2) image
    assert_eq!(suffix.suffix[0].tokens, 31);
    assert_eq!(suffix.suffix[1].tokens, 638);
    assert_eq!(
        suffix.suffix[1].image,
        Some(ImageCost {
            width: 1024,
            height: 1024,
            detail: Detail::High,
            tokens: 636,
        })
    );
    assert_eq!(suffix.section(SectionKind::Suffix), 4 + 31 + 638);
    assert_eq!(suffix.total_tokens, 4 + 4 + 31 + 638);
}

#[test]
fn saturated_total_does_not_fit_a_max_context_window() {
    let mut model = ModelLimits::deepseek();
    model.context = u64::MAX;
    model.max_output = 1;
    model.default_output = 1;
    model.text.ascii_bytes_per_token = f64::MIN_POSITIVE;
    let report = estimate(&one_segment(vec![Item::text(Role::User, "x")]), &model);
    assert_eq!(report.total_tokens, u64::MAX);
    assert_eq!(report.limit, u64::MAX);
    assert!(!report.fits, "a saturated total must fail closed");
    assert_eq!(
        report.over_tokens, 1,
        "the sentinel reports a conservative lower bound"
    );
    assert!(report.notes.iter().any(|note| note.contains("saturated")));
}

#[test]
fn compaction_does_not_admit_a_saturated_max_context_total() {
    let mut model = ModelLimits::deepseek();
    model.context = u64::MAX;
    model.max_output = 0;
    model.default_output = 0;
    model.text.ascii_bytes_per_token = f64::MIN_POSITIVE;
    let request = one_segment(vec![Item::text(Role::User, "x")]);
    let report = estimate(&request, &model);
    let plan = plan_compaction(&report, &request.history(), &CompactionPolicy::default());
    assert!(!plan.fits(), "the compaction outcome follows report.fits");
    assert!(
        plan.steps.is_empty(),
        "an unknown saturated total is not edited"
    );
    assert_eq!(plan.before_tokens, u64::MAX);
    assert_eq!(plan.after_tokens, u64::MAX);
    assert!(matches!(
        plan.failure(),
        Some(Failure::OverBudget { over_by: 1, .. })
    ));
    assert!(plan.notes.iter().any(|note| note.contains("sentinel")));
}

#[test]
fn saturated_total_never_emits_a_fitting_compaction_plan_at_smaller_context() {
    let model = ModelLimits {
        context: 100,
        max_output: 24,
        default_output: 24,
        text: TextRule {
            per_request: 0,
            per_item: u64::MAX,
            per_block: 0,
            per_tool: 0,
            ..TextRule::default()
        },
        ..ModelLimits::default()
    };
    let request = one_segment(vec![Item::text(Role::User, ""), Item::text(Role::User, "")]);
    let report = estimate(&request, &model);
    assert_eq!(report.total_tokens, u64::MAX);
    assert_eq!(report.limit, 100);
    assert!(
        !report.fits,
        "a saturated total must fail closed even against a smaller context"
    );
    let plan = plan_compaction(&report, &request.history(), &CompactionPolicy::default());
    assert!(
        !plan.fits(),
        "an unknown saturated total must never be reported as fitting"
    );
    assert!(
        plan.steps.is_empty(),
        "no delete, edit or truncate may be planned from a saturated total"
    );
    assert_eq!(plan.before_tokens, u64::MAX);
    assert_eq!(plan.after_tokens, u64::MAX);
    assert_eq!(plan.limit, 100);
    assert!(matches!(plan.failure(), Some(Failure::OverBudget { .. })));
    assert!(plan.notes.iter().any(|note| note.contains("sentinel")));
}

#[test]
fn image_tokens_follow_the_provider_window() {
    let model = ModelLimits::deepseek();
    let tokens = |w, h, d| model.image_tokens(&ImageShape::new(w, h, d));
    // ceil(1048576 * 1024 / 1690000) = ceil(635.35) = 636
    assert_eq!(tokens(1024, 1024, Detail::High), 636);
    // low is fitted into 512 x 512: ceil(262144 * 1024 / 1690000) = ceil(158.84)
    assert_eq!(tokens(512, 512, Detail::Low), 159);
    assert_eq!(tokens(1920, 1080, Detail::Low), 159);
    // below 544 x 544 the provider upscales: ceil(295936 * 1024 / 1690000) = ceil(179.31)
    assert_eq!(tokens(512, 512, Detail::High), 180);
    assert_eq!(tokens(544, 544, Detail::High), 180);
    assert_eq!(tokens(100, 100, Detail::High), 180);
    assert_eq!(tokens(0, 0, Detail::High), 180);
    // at or above 1300 x 1300 the image is scaled down to the window: the cap
    assert_eq!(tokens(1300, 1300, Detail::High), 1024);
    assert_eq!(tokens(2000, 2000, Detail::High), 1024);
    // just inside the window
    assert_eq!(tokens(1299, 1299, Detail::High), 1023);

    // Every image is computed on its own.
    let item = Item::new(
        Role::User,
        vec![
            Part::image(1024, 1024, Detail::High),
            Part::image(512, 512, Detail::Low),
        ],
    );
    let report = estimate(&one_segment(vec![item]), &model);
    assert_eq!(report.items[0].image_tokens, 636 + 159);
    assert_eq!(report.items[0].text_tokens, 0);
    assert_eq!(report.items[0].tokens, 795 + 4 + 2 * 2);
    assert_eq!(report.image_tokens, 795);

    // minimax-m4 uses its own edges: 504 low, 1288 high, no upscale floor.
    let m4 = ModelLimits::minimax_m4();
    let m4_tokens = |w, h, d| m4.image_tokens(&ImageShape::new(w, h, d));
    // ceil(1048576 * 1024 / 1658944) = ceil(647.24)
    assert_eq!(m4_tokens(1024, 1024, Detail::High), 648);
    // ceil(254016 * 1024 / 1658944) = ceil(156.79)
    assert_eq!(m4_tokens(512, 512, Detail::Low), 157);
    assert_eq!(m4_tokens(2000, 2000, Detail::High), 1024);
    // ceil(10000 * 1024 / 1658944) = ceil(6.17)
    assert_eq!(m4_tokens(100, 100, Detail::High), 7);
}

#[test]
fn tool_definitions_are_counted_from_their_wire_json() {
    let tool = ToolShape::function(
        "click",
        "Click a point.",
        json!({
            "type": "object",
            "properties": {"x": {"type": "integer"}, "y": {"type": "integer"}},
            "required": ["x", "y"],
            "additionalProperties": false
        }),
    );
    // Compact JSON, 207 bytes, all ASCII:
    // {"description":"Click a point.","name":"click","parameters":{"additionalProperties":false,
    //  "properties":{"x":{"type":"integer"},"y":{"type":"integer"}},"required":["x","y"],
    //  "type":"object"},"type":"function"}
    let wire = tool.wire_json();
    assert_eq!(wire.len(), 207);
    assert!(wire.is_ascii());
    assert_eq!(
        serde_json::from_str::<Value>(&wire).unwrap(),
        tool.definition
    );
    assert_eq!(tool.name(), Some("click"));

    let report = estimate(
        &RequestShape {
            tools: vec![tool],
            max_output: Some(0),
            ..RequestShape::default()
        },
        &ModelLimits::deepseek(),
    );
    // ceil(207 / 3.5) = 60, plus 2 framing tokens per tool.
    assert_eq!(report.tools[0].bytes, 207);
    assert_eq!(report.tools[0].name, "click");
    assert_eq!(report.tools[0].tokens, 62);
    assert_eq!(report.tool_tokens, 62);
    assert_eq!(report.section(SectionKind::Tools), 62);
    assert_eq!(report.total_tokens, 4 + 62);
    assert_eq!(report.fixed_tokens(), 66);

    // A raw provider entry is counted the same way.
    let raw = ToolShape::raw(json!({"type": "tool_search"}));
    assert_eq!(raw.name(), None);
    let report = estimate(
        &RequestShape {
            tools: vec![raw],
            max_output: Some(0),
            ..RequestShape::default()
        },
        &ModelLimits::deepseek(),
    );
    // 24 bytes -> ceil(24 / 3.5) = 7, plus 2.
    assert_eq!(report.tools[0].tokens, 9);
}

#[test]
fn output_reserve_defaults_and_clamps() {
    let ds = ModelLimits::deepseek();
    assert_eq!(ds.reserved_output(None), 2_048);
    assert_eq!(ds.reserved_output(Some(0)), 0);
    assert_eq!(ds.reserved_output(Some(64)), 64);
    assert_eq!(ds.reserved_output(Some(1_000_000)), 32_000);
    let m4 = ModelLimits::minimax_m4();
    assert_eq!(m4.reserved_output(None), 2_048);
    assert_eq!(m4.reserved_output(Some(300_000)), 256_000);

    let request = RequestShape {
        max_output: Some(100),
        ..RequestShape::default()
    };
    let report = estimate(&request, &ds);
    assert_eq!(report.reserved_output, 100);
    assert_eq!(report.input_tokens, 4);
    assert_eq!(report.total_tokens, 104);
    assert_eq!(estimate(&RequestShape::default(), &ds).reserved_output, 2_048);
    assert_eq!(
        estimate(
            &RequestShape {
                max_output: Some(u64::MAX),
                ..RequestShape::default()
            },
            &ds
        )
        .reserved_output,
        32_000
    );
}

#[test]
fn branch_cost_is_the_increment_beyond_the_anchor() {
    let path = vec![
        Segment::new(10, vec![Item::text(Role::User, ascii(100))]),
        Segment::new(11, vec![Item::text(Role::Assistant, ascii(200))]),
        Segment::new(12, vec![Item::text(Role::User, ascii(300))]),
    ];
    let request = RequestShape {
        path,
        anchor: Some(1),
        suffix: vec![Part::text(ascii(50))],
        max_output: Some(0),
        ..RequestShape::default()
    };
    let model = ModelLimits::deepseek();
    let report = estimate(&request, &model);
    // items: 29 + 6, 58 + 6, 86 + 6; suffix message: 4 + 2 + 15
    assert_eq!(
        report.segments.iter().map(|s| s.tokens).collect::<Vec<_>>(),
        vec![35, 64, 92]
    );
    assert_eq!(report.segments[1].id, 11);
    assert_eq!(report.segments[2].first_item, 2);
    assert_eq!(report.branch.prefix_tokens, 99);
    assert_eq!(report.branch.delta_tokens, 92);
    assert_eq!(report.branch.suffix_tokens, 21);
    assert_eq!(report.branch.incremental(), 113);
    assert_eq!(report.total_tokens, 4 + 99 + 92 + 21);
    assert_eq!(report.section(SectionKind::Prefix), 99);
    assert_eq!(report.section(SectionKind::Branch), 92);
    assert_eq!(report.section(SectionKind::Suffix), 21);
    assert_eq!(report.sections[1].units, 2);
    assert_eq!(report.sections[2].units, 1);

    // No anchor: the whole path is the branch.
    let root = estimate(
        &RequestShape {
            anchor: None,
            ..request.clone()
        },
        &model,
    );
    assert_eq!(root.branch.prefix_tokens, 0);
    assert_eq!(root.branch.delta_tokens, 191);
    assert_eq!(root.branch.incremental(), 212);
    assert_eq!(root.total_tokens, report.total_tokens);

    // An anchor past the end is clamped to the last segment and reported.
    let clamped = estimate(
        &RequestShape {
            anchor: Some(9),
            ..request.clone()
        },
        &model,
    );
    assert_eq!(clamped.branch.prefix_tokens, 191);
    assert_eq!(clamped.branch.delta_tokens, 0);
    assert_eq!(clamped.notes.len(), 1);
    assert_eq!(clamped.total_tokens, report.total_tokens);
}

#[test]
fn exact_limit_fits_and_one_token_over_does_not() {
    let request = one_segment(vec![
        Item::text(Role::User, ascii(1000)),
        Item::text(Role::Assistant, ascii(100)),
    ]);
    let total = estimate(&request, &ModelLimits::deepseek()).total_tokens;
    // 4 + 292 + 35 + 2048 default reserve
    assert_eq!(total, 2379);

    let exact = estimate(&request, &deepseek_with(total));
    assert_eq!(exact.limit, total);
    assert!(exact.fits);
    assert_eq!(exact.over_tokens, 0);

    let over = estimate(&request, &deepseek_with(total - 1));
    assert!(!over.fits);
    assert_eq!(over.over_tokens, 1);

    // The planner agrees: nothing to do at the limit, one deletion one token below.
    let history = request.history();
    let policy = CompactionPolicy::default();
    let empty = plan_compaction(&exact, &history, &policy);
    assert!(empty.is_empty());
    assert!(empty.fits());
    assert_eq!(empty.before_tokens, total);
    assert_eq!(empty.after_tokens, total);
    assert_eq!(empty.failure(), None);

    let plan = plan_compaction(&over, &history, &policy);
    assert!(!plan.is_empty());
    assert!(plan.fits());
    assert_eq!(plan.steps.len(), 1);
    assert_eq!(plan.steps[0].kind, StepKind::DeleteItems);
    assert_eq!(plan.steps[0].ops, vec![Op::Delete(1)]);
    assert_eq!(plan.steps[0].freed_tokens, 292);
    assert_eq!(plan.steps[0].projected_total, total - 292);
    assert_eq!(plan.steps[0].touched, vec![0]);
    assert_eq!(plan.after_tokens, total - 292);
    assert_eq!(plan.limit, total - 1);
}

/// Three segments that between them exercise all four compaction moves.
///
/// ```text
/// seg 1: system "sys" (protected)            1 + 4 + 2   =   7
///        user, one 1024x1024 high image       636 + 4 + 2 = 642
/// seg 2: user, 100 ASCII                     29 + 4 + 2  =  35
///        tool call c1                        1 + 4 + 2   =   7
///        tool result c1                      1 + 4 + 2   =   7
///        user, 1000 ASCII, undeletable       286 + 4 + 2 = 292
/// seg 3: user, one pinned 1024x1024 image     636 + 4 + 2 = 642
///        assistant, 100 ASCII, undeletable   29 + 4 + 2  =  35
/// framing 4, no tools, no output reserve                    1671
/// ```
fn compaction_fixture() -> RequestShape {
    RequestShape {
        path: vec![
            Segment::new(
                1,
                vec![
                    Item::text(Role::System, "sys"),
                    Item::image(Role::User, 1024, 1024, Detail::High),
                ],
            ),
            Segment::new(
                2,
                vec![
                    Item::text(Role::User, ascii(100)),
                    Item::text(Role::ToolCall, "c").call("c1"),
                    Item::text(Role::ToolResult, "ok").call("c1"),
                    Item::text(Role::User, ascii(1000)).deletable(false),
                ],
            ),
            Segment::new(
                3,
                vec![
                    Item::new(
                        Role::User,
                        vec![Part::Image(
                            ImageShape::new(1024, 1024, Detail::High).pinned(true),
                        )],
                    ),
                    Item::text(Role::Assistant, ascii(100)).deletable(false),
                ],
            ),
        ],
        max_output: Some(0),
        ..RequestShape::default()
    }
}

fn fixture_policy() -> CompactionPolicy {
    CompactionPolicy {
        segment_limit: 250,
        ..CompactionPolicy::default()
    }
}

#[test]
fn compaction_moves_run_in_a_fixed_order_with_authorization() {
    let request = compaction_fixture();
    let report = estimate(&request, &deepseek_with(675));
    assert_eq!(report.total_tokens, 1671);
    assert_eq!(report.over_tokens, 996);
    let plan = plan_compaction(&report, &request.history(), &fixture_policy());
    assert!(plan.fits());
    assert_eq!(plan.before_tokens, 1671);
    assert_eq!(plan.after_tokens, 671);
    assert_eq!(plan.limit, 675);

    let kinds: Vec<StepKind> = plan.steps.iter().map(|s| s.kind).collect();
    assert_eq!(
        kinds,
        vec![
            StepKind::DropImages,
            StepKind::DeleteItems,
            StepKind::EditSegments,
            StepKind::Truncate,
        ]
    );

    // 1. the oldest unpinned image goes; the system item stays
    assert_eq!(plan.steps[0].ops, vec![Op::Keep(1), Op::Delete(1)]);
    assert_eq!(plan.steps[0].touched, vec![1]);
    assert_eq!(plan.steps[0].freed_tokens, 642);
    assert_eq!(plan.steps[0].projected_total, 1029);
    // 2. the three deletable items go, the tool call together with its result
    assert_eq!(plan.steps[1].ops, vec![Op::Keep(1), Op::Delete(3)]);
    assert_eq!(plan.steps[1].touched, vec![2, 3, 4]);
    assert_eq!(plan.steps[1].freed_tokens, 49);
    assert_eq!(plan.steps[1].projected_total, 980);
    // 3. over-long segments 2 and 3 get a placeholder each; the pinned image stays
    //    "[compacted segment 2: 1 items, ~292 tokens]" = 43 chars -> 13 + 6 = 19
    //    "[compacted segment 3: 1 items, ~35 tokens]"  = 42 chars -> 12 + 6 = 18
    assert_eq!(
        plan.steps[2].ops,
        vec![
            Op::Keep(1),
            Op::Edit(1, "[compacted segment 2: 1 items, ~292 tokens]".into()),
            Op::Keep(1),
            Op::Edit(1, "[compacted segment 3: 1 items, ~35 tokens]".into()),
        ]
    );
    assert_eq!(plan.steps[2].touched, vec![5, 7]);
    assert_eq!(plan.steps[2].freed_tokens, 273 + 17);
    assert_eq!(plan.steps[2].projected_total, 690);
    // 4. segment 1 holds a protected item and segment 3 a pinned image, so the
    //    cut lands on segment 2
    assert_eq!(plan.steps[3].ops, vec![Op::Keep(1), Op::Delete(1)]);
    assert_eq!(plan.steps[3].touched, vec![5]);
    assert_eq!(plan.steps[3].freed_tokens, 19);
    assert_eq!(plan.steps[3].projected_total, 671);

    // Every step carries the authorization it needs, derived from its operations.
    for step in &plan.steps {
        assert!(step.authorization.required);
        assert_eq!(
            step.authorization,
            Authorization::of(&step.ops, step.authorization.host_only)
        );
        assert!(!step.ops.is_empty());
        for op in &step.ops {
            let n = match op {
                Op::Keep(n) | Op::Delete(n) | Op::Edit(n, _) => *n,
            };
            assert!(n > 0);
        }
    }
    assert_eq!(
        plan.steps[0].authorization,
        Authorization {
            privilege: Privilege::Delete,
            required: true,
            host_only: false,
        }
    );
    assert_eq!(
        plan.steps[1].authorization,
        Authorization {
            privilege: Privilege::Delete,
            required: true,
            host_only: false,
        }
    );
    assert_eq!(
        plan.steps[2].authorization,
        Authorization {
            privilege: Privilege::Edit,
            required: true,
            host_only: false,
        }
    );
    assert_eq!(
        plan.steps[3].authorization,
        Authorization {
            privilege: Privilege::Delete,
            required: true,
            host_only: true,
        }
    );
    assert_eq!(Authorization::of(&[], false).privilege, Privilege::None);
    assert!(!Authorization::of(&[], false).required);
}

#[test]
fn a_plan_that_cannot_fit_states_why_instead_of_cutting_further() {
    let request = compaction_fixture();
    let report = estimate(&request, &deepseek_with(400));
    let plan = plan_compaction(&report, &request.history(), &fixture_policy());
    // The same four moves run, then the plan stops: 642 pinned + 7 protected
    // + 18 placeholder + 4 framing cannot be reduced.
    assert_eq!(plan.steps.len(), 4);
    assert_eq!(plan.after_tokens, 671);
    assert!(!plan.fits());
    assert_eq!(
        plan.failure(),
        Some(&Failure::OverBudget {
            over_by: 271,
            fixed_tokens: 4,
            blockers: vec![
                Blocker::Pinned {
                    items: 1,
                    tokens: 642,
                },
                Blocker::Protected {
                    items: 1,
                    tokens: 7,
                },
            ],
        })
    );
}

#[test]
fn disabled_moves_are_reported_as_blockers() {
    let request = compaction_fixture();
    let report = estimate(&request, &deepseek_with(400));
    let policy = CompactionPolicy {
        drop_images: false,
        truncate: false,
        ..fixture_policy()
    };
    let plan = plan_compaction(&report, &request.history(), &policy);
    let kinds: Vec<StepKind> = plan.steps.iter().map(|s| s.kind).collect();
    assert_eq!(kinds, vec![StepKind::DeleteItems, StepKind::EditSegments]);
    // With image dropping off, the image item is not deleted either.
    assert_eq!(plan.steps[0].ops, vec![Op::Keep(2), Op::Delete(3)]);
    assert_eq!(plan.steps[0].freed_tokens, 49);
    assert_eq!(plan.steps[0].projected_total, 1622);
    assert_eq!(
        plan.steps[1].ops,
        vec![
            Op::Keep(2),
            Op::Edit(1, "[compacted segment 2: 1 items, ~292 tokens]".into()),
            Op::Keep(1),
            Op::Edit(1, "[compacted segment 3: 1 items, ~35 tokens]".into()),
        ]
    );
    assert_eq!(plan.steps[1].freed_tokens, 290);
    assert_eq!(plan.after_tokens, 1332);
    assert_eq!(
        plan.failure(),
        Some(&Failure::OverBudget {
            over_by: 932,
            fixed_tokens: 4,
            blockers: vec![
                Blocker::PolicyDisabled {
                    step: StepKind::DropImages,
                },
                Blocker::PolicyDisabled {
                    step: StepKind::Truncate,
                },
                Blocker::Pinned {
                    items: 1,
                    tokens: 642,
                },
                Blocker::Protected {
                    items: 1,
                    tokens: 7,
                },
            ],
        })
    );

    // Everything off: no step at all, and every move is named as a blocker.
    let off = CompactionPolicy {
        drop_images: false,
        delete_items: false,
        edit_segments: false,
        truncate: false,
        ..fixture_policy()
    };
    let plan = plan_compaction(&report, &request.history(), &off);
    assert!(plan.steps.is_empty());
    assert_eq!(plan.after_tokens, 1671);
    assert_eq!(
        plan.failure(),
        Some(&Failure::OverBudget {
            over_by: 1271,
            fixed_tokens: 4,
            blockers: vec![
                Blocker::PolicyDisabled {
                    step: StepKind::DropImages,
                },
                Blocker::PolicyDisabled {
                    step: StepKind::DeleteItems,
                },
                Blocker::PolicyDisabled {
                    step: StepKind::EditSegments,
                },
                Blocker::PolicyDisabled {
                    step: StepKind::Truncate,
                },
                Blocker::Pinned {
                    items: 1,
                    tokens: 642,
                },
                Blocker::Protected {
                    items: 1,
                    tokens: 7,
                },
                Blocker::Undeletable {
                    items: 2,
                    tokens: 327,
                },
            ],
        })
    );
}

#[test]
fn dropping_images_keeps_the_text_of_a_mixed_item() {
    let item = Item::new(
        Role::User,
        vec![Part::text("look"), Part::image(1024, 1024, Detail::High)],
    );
    let request = RequestShape {
        path: vec![Segment::new(7, vec![item])],
        max_output: Some(0),
        ..RequestShape::default()
    };
    let report = estimate(&request, &deepseek_with(100));
    // text 2 + image 636 + envelope 4 + 2 * 2
    assert_eq!(report.items[0].tokens, 646);
    assert_eq!(report.total_tokens, 650);
    let plan = plan_compaction(&report, &request.history(), &CompactionPolicy::default());
    assert_eq!(plan.steps.len(), 1);
    assert_eq!(plan.steps[0].kind, StepKind::DropImages);
    // "look\n[images dropped: 1]" = 24 chars -> 7 + 4 + 2 = 13
    assert_eq!(
        plan.steps[0].ops,
        vec![Op::Edit(1, "look\n[images dropped: 1]".into())]
    );
    assert_eq!(plan.steps[0].freed_tokens, 633);
    assert_eq!(plan.steps[0].projected_total, 17);
    assert_eq!(plan.steps[0].authorization.privilege, Privilege::Edit);
    assert!(plan.fits());

    // A mixed item with a pinned image is left alone entirely.
    let pinned = Item::new(
        Role::User,
        vec![
            Part::text("look"),
            Part::Image(ImageShape::new(1024, 1024, Detail::High).pinned(true)),
        ],
    );
    let request = RequestShape {
        path: vec![Segment::new(7, vec![pinned])],
        max_output: Some(0),
        ..RequestShape::default()
    };
    let report = estimate(&request, &deepseek_with(100));
    let plan = plan_compaction(&report, &request.history(), &CompactionPolicy::default());
    assert!(plan.steps.is_empty());
    assert_eq!(
        plan.failure(),
        Some(&Failure::OverBudget {
            over_by: 550,
            fixed_tokens: 4,
            blockers: vec![Blocker::Pinned {
                items: 1,
                tokens: 646,
            }],
        })
    );
}

#[test]
fn pinned_and_protected_items_are_never_removed() {
    let request = RequestShape {
        path: vec![Segment::new(
            1,
            vec![
                Item::text(Role::System, ascii(1000)),
                Item::new(
                    Role::User,
                    vec![Part::Image(
                        ImageShape::new(1024, 1024, Detail::High).pinned(true),
                    )],
                ),
                Item::text(Role::ToolCall, "c").call("c1"),
                Item::text(Role::ToolResult, "ok").call("c1").pinned(true),
            ],
        )],
        max_output: Some(0),
        ..RequestShape::default()
    };
    let report = estimate(&request, &deepseek_with(100));
    assert_eq!(report.total_tokens, 4 + 292 + 642 + 7 + 7);
    let policy = CompactionPolicy {
        segment_limit: 0,
        ..CompactionPolicy::default()
    };
    let plan = plan_compaction(&report, &request.history(), &policy);
    assert!(plan.steps.is_empty());
    assert_eq!(plan.after_tokens, report.total_tokens);
    // The tool call cannot go without its pinned result.
    assert_eq!(
        plan.failure(),
        Some(&Failure::OverBudget {
            over_by: report.total_tokens - 100,
            fixed_tokens: 4,
            blockers: vec![
                Blocker::Pinned {
                    items: 2,
                    tokens: 649,
                },
                Blocker::Protected {
                    items: 1,
                    tokens: 292,
                },
                Blocker::Unpaired {
                    items: 1,
                    tokens: 7,
                },
            ],
        })
    );

    // A tool item without a call id cannot be paired, so it is never touched.
    let orphan = RequestShape {
        path: vec![Segment::new(
            1,
            vec![Item::text(Role::ToolResult, ascii(1000))],
        )],
        max_output: Some(0),
        ..RequestShape::default()
    };
    let report = estimate(&orphan, &deepseek_with(100));
    let plan = plan_compaction(&report, &orphan.history(), &policy);
    assert!(plan.steps.is_empty());
    assert!(matches!(
        plan.failure(),
        Some(Failure::OverBudget { blockers, .. })
            if blockers == &vec![Blocker::Unpaired { items: 1, tokens: 292 }]
    ));
}

#[test]
fn keep_recent_items_protects_the_newest_units() {
    let image = || Item::image(Role::User, 1024, 1024, Detail::High);
    let request = RequestShape {
        path: vec![Segment::new(1, vec![image(), image(), image()])],
        max_output: Some(0),
        ..RequestShape::default()
    };
    let report = estimate(&request, &deepseek_with(1300));
    assert_eq!(report.total_tokens, 4 + 3 * 642);

    let guarded = plan_compaction(
        &report,
        &request.history(),
        &CompactionPolicy {
            keep_recent_items: 2,
            ..CompactionPolicy::default()
        },
    );
    assert_eq!(guarded.steps.len(), 1);
    assert_eq!(guarded.steps[0].kind, StepKind::DropImages);
    assert_eq!(guarded.steps[0].ops, vec![Op::Delete(1)]);
    assert_eq!(guarded.steps[0].touched, vec![0]);
    assert_eq!(guarded.after_tokens, 1288);
    assert!(guarded.fits());

    // A tighter window needs two images; the unprotected plan drops both.
    let tighter = estimate(&request, &deepseek_with(1200));
    let open = plan_compaction(&tighter, &request.history(), &CompactionPolicy::default());
    assert_eq!(open.steps[0].ops, vec![Op::Delete(2)]);
    assert_eq!(open.steps[0].touched, vec![0, 1]);
    assert_eq!(open.after_tokens, 646);
    assert!(open.fits());
}

#[test]
fn a_report_and_a_history_of_different_shapes_do_not_plan() {
    let request = compaction_fixture();
    let report = estimate(&request, &deepseek_with(400));
    let shorter = HistoryShape {
        segments: vec![Segment::new(
            1,
            vec![Item::text(Role::System, "sys")],
        )],
    };
    let plan = plan_compaction(&report, &shorter, &fixture_policy());
    assert!(plan.steps.is_empty());
    assert_eq!(
        plan.failure(),
        Some(&Failure::ShapeMismatch {
            report_items: 8,
            history_items: 1,
        })
    );
    // A different part count is a mismatch too.
    let reshaped = HistoryShape {
        segments: vec![Segment::new(
            1,
            vec![Item::text(Role::User, ascii(10)), Item::text(Role::User, ascii(10))],
        )],
    };
    assert!(matches!(
        plan_compaction(&report, &reshaped, &fixture_policy()).failure(),
        Some(Failure::ShapeMismatch { .. })
    ));
}

#[test]
fn amr_eco_has_a_separate_output_reserve_ceiling() {
    let eco = ModelLimits::preset("deepseek-v4.1-flash-eco-1214").unwrap();
    assert_eq!(eco.name, "deepseek-v4.1-flash-eco-1214");
    assert_eq!((eco.context, eco.max_output, eco.default_output), (1_000_000, 384_000, 2_048));
    assert_eq!(ModelLimits::preset("deepseek-v4.1-flash").unwrap().max_output, 32_000);
    assert!(ModelLimits::preset("deepseek-v4.1-flash-eco").is_none());
}

#[test]
fn preset_name_aliases_are_case_insensitive_and_canonicalize() {
    let deepseek = ModelLimits::deepseek();
    for alias in [
        "deepseek",
        "deepseek-flash",
        "deepseek-v4.1-flash",
        "DeepSeek",
        "DEEPSEEK-FLASH",
        "DeepSeek-V4.1-Flash",
    ] {
        let limits = ModelLimits::preset(alias).unwrap_or_else(|| panic!("alias {alias:?}"));
        assert_eq!(limits, deepseek, "alias {alias:?}");
        assert_eq!(
            limits.name, "deepseek-flash",
            "canonical name for {alias:?}"
        );
    }
    let minimax = ModelLimits::minimax_m4();
    for alias in [
        "minimax-m4",
        "minimax_m4",
        "m4",
        "MiniMax-M4",
        "MINIMAX_M4",
        "M4",
    ] {
        let limits = ModelLimits::preset(alias).unwrap_or_else(|| panic!("alias {alias:?}"));
        assert_eq!(limits, minimax, "alias {alias:?}");
        assert_eq!(limits.name, "minimax-m4", "canonical name for {alias:?}");
    }
    let eco = ModelLimits::preset("DEEPSEEK-V4.1-FLASH-ECO-1214")
        .expect("documented eco alias is case-insensitive");
    assert_eq!(eco.name, "deepseek-v4.1-flash-eco-1214");
    assert_eq!(
        (eco.context, eco.max_output, eco.default_output),
        (1_000_000, 384_000, 2_048)
    );
    for unknown in ["", "gpt", "deepseek-v4.1-flash-eco", "m40", "minimax-m4.1"] {
        assert!(
            ModelLimits::preset(unknown).is_none(),
            "unknown preset {unknown:?}"
        );
    }
}
#[test]
fn presets_serialize_and_accept_overrides() {
    assert_eq!(
        ModelLimits::preset("deepseek-flash"),
        Some(ModelLimits::deepseek())
    );
    assert_eq!(
        ModelLimits::preset("deepseek-v4.1-flash"),
        Some(ModelLimits::deepseek())
    );
    assert_eq!(
        ModelLimits::preset("MiniMax-M4"),
        Some(ModelLimits::minimax_m4())
    );
    assert_eq!(ModelLimits::preset("gpt"), None);

    let ds = ModelLimits::deepseek();
    let m4 = ModelLimits::minimax_m4();
    assert_eq!(
        (ds.context, ds.max_output, ds.default_output),
        (1_000_000, 32_000, 2_048)
    );
    assert_eq!(
        (m4.context, m4.max_output, m4.default_output),
        (1_000_000, 256_000, 2_048)
    );
    assert_eq!(
        ds.image,
        ImageRule {
            low_edge: 512,
            min_area: 544 * 544,
            max_area: 1300 * 1300,
            cap: 1024,
        }
    );
    assert_eq!(
        m4.image,
        ImageRule {
            low_edge: 504,
            min_area: 0,
            max_area: 1288 * 1288,
            cap: 1024,
        }
    );
    assert_eq!(
        ds.text,
        TextRule {
            ascii_bytes_per_token: 3.5,
            wide_chars_per_token: 1.0,
            per_request: 4,
            per_item: 4,
            per_block: 2,
            per_tool: 2,
        }
    );
    assert!(ds.validate().is_ok());
    assert!(m4.validate().is_ok());

    let tuned = ds
        .with_overrides(&json!({"context": 64000, "text": {"ascii_bytes_per_token": 4.0}}))
        .unwrap();
    assert_eq!(tuned.context, 64_000);
    assert_eq!(tuned.text.ascii_bytes_per_token, 4.0);
    assert_eq!(
        tuned.text,
        TextRule {
            ascii_bytes_per_token: 4.0,
            ..TextRule::default()
        }
    );
    assert_eq!(tuned.image, ds.image);
    assert_eq!(tuned.max_output, ds.max_output);
    // A typo in an override is an error, not a silent no-op.
    assert!(ds.with_overrides(&json!({"context_windwo": 1})).is_err());
    assert!(ds.with_overrides(&json!({"text": {"per_item": "four"}})).is_err());
    assert!(ds.with_overrides(&json!(7)).is_err());

    // Partial JSON starts from the default preset.
    let partial: ModelLimits = serde_json::from_str(r#"{"context":123}"#).unwrap();
    assert_eq!(partial.context, 123);
    assert_eq!(partial.text, TextRule::default());
    assert_eq!(partial.image, ImageRule::default());
    let round: ModelLimits = serde_json::from_str(&serde_json::to_string(&m4).unwrap()).unwrap();
    assert_eq!(round, m4);

    // Unusable coefficients never panic and never report a wrong number quietly.
    let broken = ds
        .with_overrides(&json!({"text": {"ascii_bytes_per_token": 0.0}}))
        .unwrap();
    assert!(broken.validate().is_err());
    assert_eq!(broken.text.tokens(10, 0), u64::MAX);
    let report = estimate(&one_segment(vec![Item::text(Role::User, ascii(1000))]), &broken);
    assert_eq!(report.notes.len(), 1);
    assert_eq!(report.model.text, TextRule::default());
    assert_eq!(report.items[0].text_tokens, 286);
    let broken_image = ds.with_overrides(&json!({"image": {"max_area": 0}})).unwrap();
    assert!(broken_image.validate().is_err());
    let report = estimate(
        &one_segment(vec![Item::image(Role::User, 1024, 1024, Detail::High)]),
        &broken_image,
    );
    assert_eq!(report.notes.len(), 1);
    assert_eq!(report.items[0].image_tokens, 636);
}

#[test]
fn image_rules_reject_zero_low_edge_and_cap() {
    let model = ModelLimits::deepseek();
    for (overrides, detail, expected_image_tokens) in [
        (json!({"image": {"low_edge": 0}}), Detail::Low, 159),
        (json!({"image": {"cap": 0}}), Detail::High, 636),
    ] {
        let mut request_context = overrides.clone();
        request_context["context"] = json!(100);
        let broken = model.with_overrides(&request_context).unwrap();
        assert!(!broken.image.is_valid(), "{overrides}");
        assert!(broken.validate().is_err(), "{overrides}");
        assert_eq!(
            broken.image.tokens(1024, 1024, detail),
            u64::MAX,
            "{overrides}: invalid image tokens must fail closed"
        );

        let mut shape = one_segment(vec![Item::image(Role::User, 1024, 1024, detail)]);
        shape.max_output = Some(0);
        let report = estimate(&shape, &broken);
        assert_eq!(report.notes.len(), 1, "{overrides}");
        assert!(
            report.notes[0].contains("image rule invalid"),
            "{overrides}"
        );
        assert_eq!(report.model.image, ImageRule::default(), "{overrides}");
        assert_eq!(
            report.items[0].image_tokens, expected_image_tokens,
            "{overrides}"
        );
        assert!(
            !report.fits,
            "{overrides}: corrected image cost must not fit 100 tokens"
        );
    }
}

fn node(id: u64, parent: Option<u64>, created_us: u64, bytes: u64, pinned: bool) -> NodeMeta {
    NodeMeta {
        id,
        parent,
        created_us,
        bytes,
        pinned,
    }
}

#[test]
fn age_limit_evicts_strictly_older_nodes() {
    let policy = ExpiryPolicy {
        max_age_us: Some(1_000),
        max_bytes: None,
        keep_pinned: true,
    };
    let nodes = [
        node(1, None, 0, 10, false),     // age 5000 -> evict
        node(2, None, 3_999, 10, false), // age 1001 -> evict
        node(3, None, 4_000, 10, false), // age 1000 == limit -> keep
        node(4, None, 5_000, 10, false), // age 0 -> keep
        node(5, None, 9_000, 10, false), // created later than now -> keep
    ];
    let plan = plan_expiry(&nodes, &policy, 5_000);
    assert_eq!(
        plan.evict,
        vec![
            Eviction {
                id: 1,
                bytes: 10,
                reason: EvictReason::Age { age_us: 5_000 },
            },
            Eviction {
                id: 2,
                bytes: 10,
                reason: EvictReason::Age { age_us: 1_001 },
            },
        ]
    );
    assert_eq!(plan.retained_bytes, 30);
    assert_eq!(plan.retained_nodes, 3);
    assert_eq!(plan.over_bytes, 0);
    assert!(plan.pinned_retained.is_empty());

    // No limits: nothing goes.
    let idle = plan_expiry(&nodes, &ExpiryPolicy::default(), 5_000);
    assert!(idle.evict.is_empty());
    assert_eq!(idle.retained_bytes, 50);
    assert_eq!(idle.retained_nodes, 5);
}

#[test]
fn byte_limit_evicts_oldest_first_until_it_fits() {
    let nodes = [
        node(1, None, 0, 40, false),
        node(2, None, 10, 40, false),
        node(3, None, 20, 40, false),
    ];
    let policy = ExpiryPolicy {
        max_age_us: None,
        max_bytes: Some(100),
        keep_pinned: true,
    };
    let plan = plan_expiry(&nodes, &policy, 1_000);
    assert_eq!(
        plan.evict,
        vec![Eviction {
            id: 1,
            bytes: 40,
            reason: EvictReason::Bytes { over_bytes: 20 },
        }]
    );
    assert_eq!(plan.retained_bytes, 80);
    assert_eq!(plan.retained_nodes, 2);
    assert_eq!(plan.over_bytes, 0);

    // Exactly at the limit nothing goes; one byte less evicts the oldest.
    let exact = plan_expiry(
        &nodes,
        &ExpiryPolicy {
            max_bytes: Some(120),
            ..policy
        },
        1_000,
    );
    assert!(exact.evict.is_empty());
    assert_eq!(exact.retained_bytes, 120);
    let over = plan_expiry(
        &nodes,
        &ExpiryPolicy {
            max_bytes: Some(119),
            ..policy
        },
        1_000,
    );
    assert_eq!(over.evict.len(), 1);
    assert_eq!(over.evict[0].id, 1);

    // A zero budget empties the archive, oldest first.
    let none = plan_expiry(
        &nodes,
        &ExpiryPolicy {
            max_bytes: Some(0),
            ..policy
        },
        1_000,
    );
    assert_eq!(
        none.evict.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(none.retained_bytes, 0);

    // Age runs first, so the byte pass only sees what is left. Node 3 is
    // 10 microseconds old and stays.
    let mixed = [
        node(1, None, 0, 40, false),
        node(2, None, 10, 40, false),
        node(3, None, 990, 40, false),
    ];
    let both = plan_expiry(
        &mixed,
        &ExpiryPolicy {
            max_age_us: Some(15),
            max_bytes: Some(60),
            ..policy
        },
        1_000,
    );
    // node 1 (age 1000) and node 2 (age 990) go by age; 40 bytes remain.
    assert_eq!(
        both.evict.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(both
        .evict
        .iter()
        .all(|e| matches!(e.reason, EvictReason::Age { .. })));
    assert_eq!(both.retained_bytes, 40);
}

#[test]
fn pinned_nodes_and_their_ancestors_are_never_evicted() {
    let policy = ExpiryPolicy {
        max_age_us: Some(10),
        max_bytes: Some(10),
        keep_pinned: true,
    };
    // 1 -> 2 -> 3 (pinned); 4 is an old unrelated node.
    let nodes = [
        node(1, None, 0, 50, false),
        node(2, Some(1), 0, 50, false),
        node(3, Some(2), 0, 50, true),
        node(4, None, 0, 50, false),
    ];
    let plan = plan_expiry(&nodes, &policy, 1_000);
    assert_eq!(
        plan.evict,
        vec![Eviction {
            id: 4,
            bytes: 50,
            reason: EvictReason::Age { age_us: 1_000 },
        }]
    );
    assert_eq!(plan.pinned_retained, vec![3]);
    assert_eq!(plan.retained_nodes, 3);
    assert_eq!(plan.retained_bytes, 150);
    // The byte target cannot be met; the plan says so instead of touching a pin.
    assert_eq!(plan.over_bytes, 140);

    // The pinned node is the oldest and the archive is far over budget.
    let oldest = [
        node(1, None, 0, 50, true),
        node(2, None, 10, 50, false),
        node(3, None, 20, 50, false),
    ];
    let plan = plan_expiry(&oldest, &policy, 1_000);
    assert_eq!(
        plan.evict.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![2, 3]
    );
    assert_eq!(plan.pinned_retained, vec![1]);
    assert_eq!(plan.retained_bytes, 50);
    assert_eq!(plan.over_bytes, 40);

    // With keep_pinned off the age limit takes the pinned node, and its
    // ancestors follow because a child cannot outlive them.
    let loose = plan_expiry(
        &nodes,
        &ExpiryPolicy {
            keep_pinned: false,
            ..policy
        },
        1_000,
    );
    assert_eq!(
        loose.evict.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![3, 2, 1, 4]
    );
    assert!(loose.pinned_retained.is_empty());
    assert_eq!(loose.retained_bytes, 0);
    assert_eq!(loose.over_bytes, 0);

    let json: ExpiryPolicy = serde_json::from_str("{}").unwrap();
    assert_eq!(json, ExpiryPolicy::default());
    assert_eq!(
        ExpiryPolicy::default(),
        ExpiryPolicy {
            max_age_us: None,
            max_bytes: None,
            keep_pinned: true,
        }
    );
}

#[test]
fn a_node_with_a_retained_descendant_stays() {
    let policy = ExpiryPolicy {
        max_age_us: Some(100),
        max_bytes: None,
        keep_pinned: true,
    };
    // The parent is old, the child is not: a checkpoint is loaded by walking
    // its parent chain, so the parent has to stay.
    let nodes = [node(1, None, 0, 10, false), node(2, Some(1), 900, 10, false)];
    let plan = plan_expiry(&nodes, &policy, 1_000);
    assert!(plan.evict.is_empty());
    assert_eq!(plan.retained_nodes, 2);
    assert_eq!(plan.retained_bytes, 20);

    // Both old: the child goes first, then the parent.
    let both = [node(1, None, 0, 10, false), node(2, Some(1), 100, 10, false)];
    let plan = plan_expiry(&both, &policy, 1_000);
    assert_eq!(plan.evict.iter().map(|e| e.id).collect::<Vec<_>>(), vec![2, 1]);

    // The byte limit obeys the same rule: only the child can go.
    let bytes = ExpiryPolicy {
        max_age_us: None,
        max_bytes: Some(15),
        keep_pinned: true,
    };
    let plan = plan_expiry(&nodes, &bytes, 1_000);
    assert_eq!(plan.evict.iter().map(|e| e.id).collect::<Vec<_>>(), vec![2]);
    assert_eq!(plan.retained_bytes, 10);

    // A parent that is not in the slice makes the node a root.
    let orphan = [node(7, Some(99), 0, 10, false)];
    let plan = plan_expiry(&orphan, &policy, 1_000);
    assert_eq!(plan.evict.len(), 1);

    // A parent cycle can never be emptied.
    let cycle = [node(1, Some(2), 0, 10, false), node(2, Some(1), 0, 10, false)];
    let plan = plan_expiry(&cycle, &policy, 1_000);
    assert!(plan.evict.is_empty());
    assert_eq!(plan.retained_nodes, 2);
    assert_eq!(plan.malformed, vec![1, 2]);

    // A duplicate id is ambiguous; the first entry wins.
    let dup = [node(1, None, 0, 10, false), node(1, None, 900, 99, false)];
    let plan = plan_expiry(&dup, &policy, 1_000);
    assert_eq!(plan.evict.len(), 1);
    assert_eq!(plan.retained_bytes, 0);
    assert!(plan.malformed.is_empty());
}

#[test]
fn malformed_parents_are_never_evicted() {
    let policy = ExpiryPolicy {
        max_age_us: Some(10),
        max_bytes: Some(0),
        keep_pinned: true,
    };
    let nodes = [
        node(1, Some(2), 0, 10, false), // 1 <-> 2 is a cycle
        node(2, Some(1), 0, 10, false),
        node(3, Some(1), 0, 10, false), // hangs below the cycle
        node(4, Some(4), 0, 10, false), // its own parent
        node(5, None, 0, 10, false),    // ordinary
    ];
    let plan = plan_expiry(&nodes, &policy, 1_000);
    assert_eq!(plan.evict.iter().map(|e| e.id).collect::<Vec<_>>(), vec![5]);
    assert_eq!(plan.malformed, vec![1, 2, 3, 4]);
    assert_eq!(plan.retained_nodes, 4);
    assert_eq!(plan.retained_bytes, 40);
    assert_eq!(plan.over_bytes, 40);

    // `keep_pinned` does not change it: a malformed chain is never cut.
    let loose = plan_expiry(
        &nodes,
        &ExpiryPolicy {
            keep_pinned: false,
            ..policy
        },
        1_000,
    );
    assert_eq!(loose.evict.iter().map(|e| e.id).collect::<Vec<_>>(), vec![5]);
    assert_eq!(loose.malformed, vec![1, 2, 3, 4]);

    // A clean forest reports nothing malformed.
    let clean = [
        node(1, None, 0, 10, false),
        node(2, Some(1), 0, 10, false),
        node(3, Some(99), 0, 10, false),
    ];
    assert!(plan_expiry(&clean, &policy, 1_000).malformed.is_empty());
}

/// Deterministic xorshift; no dependency, same sequence on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound.max(1)
    }

    fn chance(&mut self, one_in: u64) -> bool {
        self.next(one_in) == 0
    }
}

/// One unit of the history while a plan is replayed.
#[derive(Clone, PartialEq)]
enum Unit {
    Original(usize),
    Text(String),
}

/// The cursor semantics of `history.rs`: a zero or out-of-range count is
/// rejected and an unmentioned tail is kept.
fn replay(units: &[Unit], ops: &[Op]) -> Vec<Unit> {
    let mut rest = units;
    let mut out = Vec::new();
    for op in ops {
        let n = match op {
            Op::Keep(n) | Op::Delete(n) | Op::Edit(n, _) => *n,
        };
        assert!(n > 0 && n <= rest.len(), "{op:?} over {} units", rest.len());
        let (head, tail) = rest.split_at(n);
        match op {
            Op::Keep(_) => out.extend_from_slice(head),
            Op::Delete(_) => {}
            Op::Edit(_, text) => out.push(Unit::Text(text.clone())),
        }
        rest = tail;
    }
    out.extend_from_slice(rest);
    out
}

#[test]
fn plans_stay_consistent_across_many_shapes() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    fn flags(rng: &mut Rng, item: Item) -> Item {
        let item = if rng.chance(6) {
            item.pinned(true)
        } else {
            item
        };
        if rng.chance(4) {
            item.deletable(false)
        } else {
            item
        }
    }
    let mut fits = 0;
    let mut failed = 0;
    let mut kinds = [0usize; 4]; let mut compacted = 0;
    for round in 0..400 {
        let mut path = Vec::new();
        let mut calls = 0;
        for s in 0..1 + rng.next(4) {
            let mut items = Vec::new();
            for _ in 0..1 + rng.next(5) {
                let item = match rng.next(5) {
                    0 => {
                        let width = 64 + rng.next(2000) as u32;
                        let height = 64 + rng.next(2000) as u32;
                        let detail = if rng.chance(2) {
                            Detail::Low
                        } else {
                            Detail::High
                        };
                        Item::image(Role::User, width, height, detail)
                    }
                    1 => {
                        // A call and its result, sometimes with a filler item between them.
                        calls += 1;
                        let id = format!("c{calls}");
                        items.push(flags(&mut rng, Item::text(Role::ToolCall, "c").call(&id)));
                        if rng.chance(3) {
                            let filler = ascii(rng.next(300) as usize);
                            items.push(flags(&mut rng, Item::text(Role::User, filler)));
                        }
                        Item::text(Role::ToolResult, "ok").call(&id)
                    }
                    2 => Item::text(Role::System, ascii(rng.next(400) as usize)),
                    3 => {
                        let text = ascii(rng.next(50) as usize);
                        let pinned = rng.chance(2);
                        Item::new(
                            Role::User,
                            vec![
                                Part::text(text),
                                Part::Image(
                                    ImageShape::new(1024, 1024, Detail::High).pinned(pinned),
                                ),
                            ],
                        )
                    }
                    _ => {
                        let role = if rng.chance(2) {
                            Role::Assistant
                        } else {
                            Role::User
                        };
                        Item::text(role, ascii(rng.next(1500) as usize))
                    }
                };
                items.push(flags(&mut rng, item));
            }
            path.push(Segment::new(s + 1, items));
        }
        let request = RequestShape {
            path,
            max_output: Some(rng.next(300)),
            ..RequestShape::default()
        };
        let history = request.history();
        let flat: Vec<&Item> = history.items().map(|(_, item)| item).collect();
        let total = estimate(&request, &ModelLimits::deepseek()).total_tokens;
        // Between 20% and 139% of the request: sometimes it already fits,
        // sometimes even an empty history would not.
        let limit = (total * (20 + rng.next(120)) / 100).max(1);
        let report = estimate(&request, &deepseek_with(limit));
        let policy = CompactionPolicy {
            drop_images: !rng.chance(4),
            delete_items: !rng.chance(4),
            edit_segments: !rng.chance(4),
            truncate: !rng.chance(4),
            segment_limit: rng.next(1000),
            keep_recent_items: rng.next(4) as usize,
            ..CompactionPolicy::default()
        };
        let plan = plan_compaction(&report, &history, &policy);
        assert!(plan.notes.is_empty(), "round {round}: {:?}", plan.notes);
        let rule = report.model.text;
        let outside = report.total_tokens - report.items.iter().map(|c| c.tokens).sum::<u64>();

        let mut units: Vec<Unit> = (0..flat.len()).map(Unit::Original).collect();
        let mut last = report.total_tokens;
        let mut last_kind: Option<StepKind> = None;
        for step in &plan.steps {
            // Fixed order, never the same move twice.
            if let Some(previous) = last_kind {
                assert!((previous as u8) < (step.kind as u8), "round {round}");
            }
            last_kind = Some(step.kind);
            kinds[step.kind as usize] += 1;
            assert_eq!(
                step.authorization,
                Authorization::of(&step.ops, step.authorization.host_only)
            );
            assert!(step.authorization.required);
            assert_eq!(step.authorization.host_only, step.kind == StepKind::Truncate);

            let next = replay(&units, &step.ops);
            // Nothing pinned or protected left the history.
            for unit in &units {
                if let Unit::Original(i) = unit
                    && !next.contains(unit)
                {
                    let item = flat[*i];
                    assert!(!item.is_protected(), "round {round}: {item:?}");
                    assert!(
                        !item.pinned && !item.images().any(|image| image.pinned),
                        "round {round}: {item:?}"
                    );
                }
            }
            // Every remaining call still has exactly one result and vice versa.
            let mut seen: Vec<(&str, u8, u8)> = Vec::new();
            for unit in &next {
                if let Unit::Original(i) = unit
                    && let Some(id) = flat[*i].call_id.as_deref()
                {
                    let entry = match seen.iter_mut().find(|(key, _, _)| *key == id) {
                        Some(entry) => entry,
                        None => {
                            seen.push((id, 0, 0));
                            seen.last_mut().unwrap()
                        }
                    };
                    if flat[*i].role == Role::ToolCall {
                        entry.1 += 1;
                    } else {
                        entry.2 += 1;
                    }
                }
            }
            for (id, calls, results) in &seen {
                assert!(
                    *calls == 1 && *results == 1,
                    "round {round}: {id} has {calls} calls and {results} results"
                );
            }
            // The projection is the real cost of what is left.
            let tokens = next
                .iter()
                .map(|unit| match unit {
                    Unit::Original(i) => report.items[*i].tokens,
                    Unit::Text(text) => rule.message_tokens(text),
                })
                .sum::<u64>()
                + outside;
            assert_eq!(tokens, step.projected_total, "round {round}");
            assert!(tokens <= last, "round {round}");
            assert_eq!(last - tokens, step.freed_tokens, "round {round}");
            last = tokens;
            units = next;
        }
        assert_eq!(plan.after_tokens, last, "round {round}");
        assert_eq!(plan.before_tokens, report.total_tokens);
        if report.fits {
            assert!(plan.is_empty() && plan.fits());
            fits += 1;
        } else if plan.fits() {
            compacted += 1;
            assert!(last <= limit);
            assert!(!plan.is_empty());
        } else {
            assert!(last > limit);
            assert!(matches!(plan.failure(), Some(Failure::OverBudget { .. })));
            failed += 1;
        }
    }
    // The generator has to reach all three outcomes and every move.
    assert!(fits > 0 && compacted > 0 && failed > 0);
    assert!(kinds.iter().all(|&count| count > 0), "{kinds:?}");
}

/// A unit that may sit between a tool call and its result.
fn filler(rng: &mut Rng) -> Item {
    let item = match rng.next(6) {
        0 => Item::text(Role::User, ascii(rng.next(40) as usize)).pinned(true),
        1 => Item::text(Role::System, ascii(rng.next(40) as usize)),
        2 => Item::image(Role::User, 640, 640, Detail::High),
        3 => Item::text(Role::User, ascii(1000)),
        4 => Item::new(
            Role::User,
            vec![Part::text("look"), Part::image(1024, 1024, Detail::High)],
        ),
        _ => Item::text(Role::Assistant, ascii(rng.next(300) as usize)),
    };
    if rng.chance(3) {
        item.deletable(false)
    } else {
        item
    }
}

/// One tool pair. The call id names the family `history.rs` pairs on:
/// `f` function, `c` custom tool, `s` tool search.
fn tool_pair(rng: &mut Rng, n: u32) -> (Item, Item) {
    let id = format!("{}{n}", ["f", "c", "s"][(n % 3) as usize]);
    let call = Item::text(Role::ToolCall, "c").call(&id);
    let result = Item::text(Role::ToolResult, "ok").call(&id);
    (
        if rng.chance(5) {
            call.pinned(true)
        } else if rng.chance(5) {
            call.deletable(false)
        } else {
            call
        },
        if rng.chance(5) {
            result.pinned(true)
        } else if rng.chance(5) {
            result.deletable(false)
        } else {
            result
        },
    )
}

/// A history with tool pairs in every arrangement: adjacent, split by one or
/// more fillers, and nested inside another pair's span.
fn paired_history(rng: &mut Rng) -> Vec<Segment> {
    let mut segments = Vec::new();
    let mut calls = 0;
    for s in 0..1 + rng.next(3) {
        let mut items = Vec::new();
        for _ in 0..1 + rng.next(4) {
            match rng.next(6) {
                0 | 1 => {
                    calls += 1;
                    let (call, result) = tool_pair(rng, calls);
                    items.push(call);
                    for _ in 0..rng.next(3) {
                        items.push(filler(rng));
                    }
                    if rng.chance(4) {
                        calls += 1;
                        let (inner_call, inner_result) = tool_pair(rng, calls);
                        items.push(inner_call);
                        items.push(inner_result);
                    }
                    items.push(result);
                }
                2 => items.push(filler(rng)),
                _ => items.push(Item::text(Role::User, ascii(rng.next(1200) as usize))),
            }
        }
        segments.push(Segment::new(s + 1, items));
    }
    segments
}

fn random_case(rng: &mut Rng) -> (RequestShape, BudgetReport, CompactionPolicy, CompactionPlan) {
    let request = RequestShape {
        path: paired_history(rng),
        max_output: Some(rng.next(200)),
        ..RequestShape::default()
    };
    let history = request.history();
    let total = estimate(&request, &ModelLimits::deepseek()).total_tokens;
    let limit = (total * (10 + rng.next(120)) / 100).max(1);
    let report = estimate(&request, &deepseek_with(limit));
    let policy = CompactionPolicy {
        drop_images: !rng.chance(4),
        delete_items: !rng.chance(4),
        edit_segments: !rng.chance(4),
        truncate: !rng.chance(4),
        segment_limit: rng.next(600),
        keep_recent_items: rng.next(4) as usize,
        ..CompactionPolicy::default()
    };
    let plan = plan_compaction(&report, &history, &policy);
    (request, report, policy, plan)
}

#[test]
fn no_interval_separates_a_tool_call_from_its_result() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut intervals = 0;
    let mut pairs_seen = 0;
    for round in 0..800 {
        let (request, _, _, plan) = random_case(&mut rng);
        let history = request.history();
        let flat: Vec<&Item> = history.items().map(|(_, item)| item).collect();
        // The safety net must never have to fire.
        assert!(plan.notes.is_empty(), "round {round}: {:?}", plan.notes);
        let mut units: Vec<Unit> = (0..flat.len()).map(Unit::Original).collect();
        for step in &plan.steps {
            let mut cursor = 0;
            for op in &step.ops {
                let n = match op {
                    Op::Keep(n) | Op::Delete(n) | Op::Edit(n, _) => *n,
                };
                assert!(n > 0 && n <= units.len() - cursor, "round {round}: {op:?}");
                if !matches!(op, Op::Keep(_)) {
                    intervals += 1;
                    // Every call id is whole inside this interval or whole outside it.
                    let mut counts: HashMap<&str, (usize, usize)> = HashMap::new();
                    for (index, unit) in units.iter().enumerate() {
                        if let Unit::Original(i) = unit
                            && let Some(id) = flat[*i].call_id.as_deref()
                        {
                            let entry = counts.entry(id).or_insert((0, 0));
                            entry.1 += 1;
                            if index >= cursor && index < cursor + n {
                                entry.0 += 1;
                            }
                        }
                    }
                    pairs_seen += counts.len();
                    for (id, (inside, all)) in &counts {
                        assert!(
                            *inside == 0 || *inside == *all,
                            "round {round}: {op:?} in {:?} splits {id}: {inside} of {all}",
                            step.kind
                        );
                    }
                }
                cursor += n;
            }
            units = replay(&units, &step.ops);
        }
    }
    // The generator has to produce intervals that actually contain pairs.
    assert!(intervals > 200 && pairs_seen > 100, "{intervals} {pairs_seen}");
}

#[test]
fn a_pair_split_by_an_uncompactable_unit_stays_whole() {
    let request = RequestShape {
        path: vec![Segment::new(
            1,
            vec![
                Item::text(Role::ToolCall, "c").call("f1"),
                Item::text(Role::User, "filler").pinned(true),
                Item::text(Role::ToolResult, "ok").call("f1"),
                Item::text(Role::User, ascii(1000)),
            ],
        )],
        max_output: Some(0),
        ..RequestShape::default()
    };
    let report = estimate(&request, &deepseek_with(100));
    // 4 framing; call 1 + 6; filler 2 + 6; result 1 + 6; long item 286 + 6
    assert_eq!(report.total_tokens, 4 + 7 + 8 + 7 + 292);
    let policy = CompactionPolicy {
        drop_images: false,
        delete_items: false,
        truncate: false,
        segment_limit: 10,
        ..CompactionPolicy::default()
    };
    let plan = plan_compaction(&report, &request.history(), &policy);
    assert!(plan.notes.is_empty());
    assert!(plan.fits());
    assert_eq!(plan.steps.len(), 1);
    assert_eq!(plan.steps[0].kind, StepKind::EditSegments);
    // Only the long item is compacted. The call and its result both stay, so
    // the pair is not separated.
    assert_eq!(
        plan.steps[0].ops,
        vec![
            Op::Keep(3),
            Op::Edit(1, "[compacted segment 1: 1 items, ~292 tokens]".into())
        ]
    );
    assert_eq!(plan.steps[0].touched, vec![3]);
    assert_eq!(plan.after_tokens, 45);

    // With the filler compactable the pair and the filler go as one interval.
    let mut open = request.clone();
    open.path[0].items[1] = Item::text(Role::User, "filler");
    let report = estimate(&open, &deepseek_with(100));
    let plan = plan_compaction(&report, &open.history(), &policy);
    assert_eq!(
        plan.steps[0].ops,
        vec![Op::Edit(4, "[compacted segment 1: 4 items, ~314 tokens]".into())]
    );
    assert_eq!(plan.steps[0].touched, vec![0, 1, 2, 3]);
    assert!(plan.notes.is_empty());
}

#[test]
fn fixed_tokens_include_the_injected_blocks() {
    let request = RequestShape {
        path: vec![Segment::new(1, vec![Item::text(Role::User, ascii(10))])],
        suffix: vec![Part::text(ascii(4000))],
        max_output: Some(0),
        ..RequestShape::default()
    };
    let report = estimate(&request, &deepseek_with(100));
    // item 3 + 6 = 9; suffix message 4 + 2 + 1143 = 1149; framing 4
    assert_eq!(report.total_tokens, 1162);
    assert_eq!(report.section(SectionKind::Suffix), 1149);
    assert_eq!(report.fixed_tokens(), 1153);
    let plan = plan_compaction(&report, &request.history(), &CompactionPolicy::default());
    // The one history item goes; what is left is exactly the fixed part.
    assert_eq!(plan.steps.len(), 1);
    assert_eq!(plan.steps[0].ops, vec![Op::Delete(1)]);
    assert_eq!(plan.after_tokens, 1153);
    assert_eq!(
        plan.failure(),
        Some(&Failure::OverBudget {
            over_by: 1053,
            fixed_tokens: 1153,
            blockers: vec![],
        })
    );
}

#[test]
fn truncation_respects_keep_recent_items() {
    let item = || Item::text(Role::User, ascii(100));
    let request = RequestShape {
        path: vec![Segment::new(1, vec![item(), item(), item()])],
        max_output: Some(0),
        ..RequestShape::default()
    };
    let report = estimate(&request, &deepseek_with(10));
    assert_eq!(report.total_tokens, 4 + 3 * 35);
    let policy = |keep| CompactionPolicy {
        keep_recent_items: keep,
        ..CompactionPolicy::default()
    };

    // Every item is among the newest: no move may touch anything, the
    // truncation included.
    let all = plan_compaction(&report, &request.history(), &policy(3));
    assert!(all.steps.is_empty());
    assert_eq!(
        all.failure(),
        Some(&Failure::OverBudget {
            over_by: 99,
            fixed_tokens: 4,
            blockers: vec![Blocker::Recent {
                items: 3,
                tokens: 105,
            }],
        })
    );

    // Only the newest item is protected: the two older ones are deleted, the
    // newest stays and the plan says why it stopped.
    let one = plan_compaction(&report, &request.history(), &policy(1));
    assert_eq!(one.steps.len(), 1);
    assert_eq!(one.steps[0].kind, StepKind::DeleteItems);
    assert_eq!(one.steps[0].ops, vec![Op::Delete(2)]);
    assert_eq!(one.after_tokens, 39);
    assert_eq!(
        one.failure(),
        Some(&Failure::OverBudget {
            over_by: 29,
            fixed_tokens: 4,
            blockers: vec![Blocker::Recent {
                items: 1,
                tokens: 35,
            }],
        })
    );

    // Undeletable items are not deleted first, so the truncation is what the
    // protection has to stop.
    let held = RequestShape {
        path: vec![Segment::new(
            1,
            vec![item().deletable(false), item().deletable(false), item().deletable(false)],
        )],
        max_output: Some(0),
        ..RequestShape::default()
    };
    let report = estimate(&held, &deepseek_with(10));
    let stopped = plan_compaction(&report, &held.history(), &policy(1));
    assert!(stopped.steps.is_empty());
    assert_eq!(
        stopped.failure(),
        Some(&Failure::OverBudget {
            over_by: 99,
            fixed_tokens: 4,
            blockers: vec![
                Blocker::Recent {
                    items: 1,
                    tokens: 35,
                },
                Blocker::Undeletable {
                    items: 2,
                    tokens: 70,
                },
            ],
        })
    );
    // With nothing protected the host rewind cuts the whole segment.
    let cut = plan_compaction(&report, &held.history(), &policy(0));
    assert_eq!(cut.steps.len(), 1);
    assert_eq!(cut.steps[0].kind, StepKind::Truncate);
    assert_eq!(cut.steps[0].ops, vec![Op::Delete(3)]);
    assert_eq!(cut.steps[0].touched, vec![0, 1, 2]);
    assert!(cut.fits());
}

#[test]
fn truncate_removes_adjacent_segments_holding_a_cross_segment_tool_pair() {
    let request = RequestShape {
        path: vec![
            Segment::new(1, vec![Item::text(Role::ToolCall, "c").call("c1")]),
            Segment::new(2, vec![Item::text(Role::ToolResult, "ok").call("c1")]),
        ],
        max_output: Some(0),
        ..RequestShape::default()
    };
    let report = estimate(&request, &deepseek_with(4));
    let policy = CompactionPolicy {
        drop_images: false,
        delete_items: false,
        edit_segments: false,
        truncate: true,
        keep_recent_items: 0,
        ..CompactionPolicy::default()
    };
    let plan = plan_compaction(&report, &request.history(), &policy);
    assert_eq!(
        plan.steps.len(),
        1,
        "both old segments are one contiguous cut"
    );
    assert_eq!(plan.steps[0].kind, StepKind::Truncate);
    assert_eq!(plan.steps[0].ops, vec![Op::Delete(2)]);
    assert!(plan.fits());
    assert_eq!(plan.after_tokens, 4);
    assert!(plan.notes.is_empty());
}

#[test]
fn truncate_keeps_a_cross_segment_pair_when_its_partner_segment_is_pinned() {
    let request = RequestShape {
        path: vec![
            Segment::new(1, vec![Item::text(Role::ToolCall, "c").call("c1")]),
            Segment::new(
                2,
                vec![Item::text(Role::ToolResult, "ok").call("c1").pinned(true)],
            ),
            Segment::new(3, vec![Item::text(Role::User, ascii(100))]),
        ],
        max_output: Some(0),
        ..RequestShape::default()
    };
    let report = estimate(&request, &deepseek_with(18));
    let policy = CompactionPolicy {
        drop_images: false,
        delete_items: false,
        edit_segments: false,
        truncate: true,
        keep_recent_items: 0,
        ..CompactionPolicy::default()
    };
    let plan = plan_compaction(&report, &request.history(), &policy);
    assert_eq!(plan.steps.len(), 1);
    assert_eq!(plan.steps[0].kind, StepKind::Truncate);
    assert_eq!(plan.steps[0].ops, vec![Op::Keep(2), Op::Delete(1)]);
    assert!(plan.fits());
    assert_eq!(plan.after_tokens, 18);
}

#[test]
fn an_anchor_on_an_empty_path_is_reported_as_ignored() {
    let request = RequestShape {
        anchor: Some(0),
        max_output: Some(0),
        ..RequestShape::default()
    };
    let report = estimate(&request, &ModelLimits::deepseek());
    assert_eq!(report.notes, vec!["anchor 0 ignored: the path is empty"]);
    assert_eq!(report.branch, BranchCost::default());
    assert_eq!(report.total_tokens, 4);
}

/// The Responses item a shape item stands for.
#[cfg(feature = "sqlite")]
fn to_responses(item: &Item) -> Value {
    let text = item.joined_text();
    match item.role {
        Role::System => json!({"role": "system", "content": text}),
        Role::Developer => json!({"role": "developer", "content": text}),
        Role::ToolCall | Role::ToolResult => {
            let id = item.call_id.clone().unwrap_or_default();
            // The first letter of the call id names the family `history.rs`
            // pairs on: function, custom tool, tool search.
            let (call, output) = match id.as_bytes().first() {
                Some(b'c') => ("custom_tool_call", "custom_tool_call_output"),
                Some(b's') => ("tool_search_call", "tool_search_output"),
                _ => ("function_call", "function_call_output"),
            };
            if item.role == Role::ToolCall {
                json!({"type": call, "call_id": id, "name": "demo", "arguments": "{}"})
            } else {
                json!({"type": output, "call_id": id, "output": text})
            }
        }
        Role::User | Role::Assistant | Role::Other => {
            let assistant = item.role == Role::Assistant;
            let content: Vec<Value> = item
                .parts
                .iter()
                .map(|part| match part {
                    Part::Text(t) => json!({
                        "type": if assistant { "output_text" } else { "input_text" },
                        "text": t
                    }),
                    Part::Image(_) => json!({
                        "type": "input_image",
                        "image_url": "https://example.com/frame.png"
                    }),
                })
                .collect();
            json!({
                "role": if assistant { "assistant" } else { "user" },
                "content": content
            })
        }
    }
}

#[cfg(feature = "sqlite")]
#[test]
fn planned_operations_execute_against_the_archive() {
    use hyperreactor_kernel::{
        history::{Archive, Error},
        inference::Protocol,
        prompt::CachePoint,
    };

    let request = compaction_fixture();
    let report = estimate(&request, &deepseek_with(675));
    let plan = plan_compaction(&report, &request.history(), &fixture_policy());
    assert!(plan.fits());

    let items: Vec<Value> = request
        .path
        .iter()
        .flat_map(|segment| segment.items.iter())
        .map(to_responses)
        .collect();
    assert_eq!(items.len(), 8);
    let point = CachePoint::committed(items, vec![], Protocol::Functions).unwrap();
    let mut db = Archive::open(":memory:").unwrap();
    let root = db.save(&point).unwrap();

    // What the planner refuses to emit, history.rs rejects.
    assert!(matches!(
        db.edit(root, &[hyperreactor_kernel::history::Op::Delete(1)]),
        Err(Error::Protected)
    ));
    assert!(matches!(
        db.edit(
            root,
            &[
                hyperreactor_kernel::history::Op::Keep(3),
                hyperreactor_kernel::history::Op::Delete(1)
            ]
        ),
        Err(Error::Unpaired)
    ));
    assert!(matches!(
        db.edit(root, &[hyperreactor_kernel::history::Op::Keep(9)]),
        Err(Error::Invalid)
    ));

    let mut id = root;
    for step in &plan.steps {
        let ops: Vec<hyperreactor_kernel::history::Op> = step.ops.iter().map(Into::into).collect();
        id = db
            .edit(id, &ops)
            .unwrap_or_else(|e| panic!("{:?} was rejected: {e:?}", step.kind));
    }
    let left: Vec<Value> = db.load(id).unwrap().items().cloned().collect();
    assert_eq!(left.len(), 3);
    assert_eq!(left[0], json!({"role": "system", "content": "sys"}));
    assert_eq!(left[1]["content"][0]["type"], "input_image");
    assert_eq!(
        left[2],
        json!({"role": "user", "content": "[compacted segment 3: 1 items, ~35 tokens]"})
    );
    // The original version is untouched.
    assert_eq!(db.load(root).unwrap().items().count(), 8);
}

#[cfg(feature = "sqlite")]
#[test]
fn a_pair_behind_an_uncompactable_unit_survives_the_archive() {
    use hyperreactor_kernel::{
        history::{Archive, Op as HistoryOp},
        inference::Protocol,
        prompt::CachePoint,
    };

    let request = RequestShape {
        path: vec![Segment::new(
            1,
            vec![
                Item::text(Role::ToolCall, "c").call("f1"),
                Item::text(Role::User, "filler").pinned(true),
                Item::text(Role::ToolResult, "ok").call("f1"),
                Item::text(Role::User, ascii(1000)),
            ],
        )],
        max_output: Some(0),
        ..RequestShape::default()
    };
    let report = estimate(&request, &deepseek_with(100));
    let policy = CompactionPolicy {
        drop_images: false,
        delete_items: false,
        truncate: false,
        segment_limit: 10,
        ..CompactionPolicy::default()
    };
    let plan = plan_compaction(&report, &request.history(), &policy);
    let items: Vec<Value> = request
        .path
        .iter()
        .flat_map(|segment| segment.items.iter())
        .map(to_responses)
        .collect();
    let point = CachePoint::committed(items, vec![], Protocol::Functions).unwrap();
    let mut db = Archive::open(":memory:").unwrap();
    let mut id = db.save(&point).unwrap();
    for step in &plan.steps {
        let ops: Vec<HistoryOp> = step.ops.iter().map(Into::into).collect();
        id = db
            .edit(id, &ops)
            .unwrap_or_else(|e| panic!("{:?} was rejected: {e:?}", step.kind));
    }
    let left: Vec<Value> = db.load(id).unwrap().items().cloned().collect();
    assert_eq!(left.len(), 4);
    assert_eq!(left[0]["type"], "function_call");
    assert_eq!(left[2]["type"], "function_call_output");
    assert_eq!(
        left[3],
        json!({"role": "user", "content": "[compacted segment 1: 1 items, ~292 tokens]"})
    );
}

#[cfg(feature = "sqlite")]
#[test]
fn random_plans_execute_against_the_archive() {
    use hyperreactor_kernel::{
        history::{Archive, Op as HistoryOp},
        inference::Protocol,
        prompt::CachePoint,
    };

    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let mut edits = 0;
    let mut families = [0usize; 3];
    for round in 0..150 {
        let (request, _, _, plan) = random_case(&mut rng);
        assert!(plan.notes.is_empty(), "round {round}: {:?}", plan.notes);
        let items: Vec<Value> = request
            .path
            .iter()
            .flat_map(|segment| segment.items.iter())
            .map(to_responses)
            .collect();
        for item in &items {
            match item["type"].as_str() {
                Some("function_call") => families[0] += 1,
                Some("custom_tool_call") => families[1] += 1,
                Some("tool_search_call") => families[2] += 1,
                _ => {}
            }
        }
        let point = CachePoint::committed(items, vec![], Protocol::Functions).unwrap();
        let mut db = Archive::open(":memory:").unwrap();
        let mut id = db.save(&point).unwrap();
        for step in &plan.steps {
            let ops: Vec<HistoryOp> = step.ops.iter().map(Into::into).collect();
            id = db
                .edit(id, &ops)
                .unwrap_or_else(|e| panic!("round {round}: {:?} was rejected: {e:?}", step.kind));
            edits += 1;
        }
    }
    // The generator has to reach every family and enough edit calls.
    assert!(edits > 100, "{edits}");
    assert!(families.iter().all(|&count| count > 0), "{families:?}");
}
