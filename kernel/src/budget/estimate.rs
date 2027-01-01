//! Estimation of one request against one model. Pure: no request is sent.

use super::{
    limits::{ModelLimits, TextRule},
    shape::{Detail, Item, Part, RequestShape, ToolShape},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Cost of one Responses item of the expanded path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemCost {
    /// Index of the path segment the item belongs to.
    pub segment: usize,
    /// Number of content parts.
    pub parts: usize,
    pub text_tokens: u64,
    pub image_tokens: u64,
    /// Text, images and envelope together.
    pub tokens: u64,
}

/// Cost of one checkpoint delta.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentCost {
    pub id: u64,
    /// Index of the segment's first item in `BudgetReport::items`.
    pub first_item: usize,
    pub items: usize,
    pub tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageCost {
    pub width: u32,
    pub height: u32,
    pub detail: Detail,
    pub tokens: u64,
}

/// Cost of one injected block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockCost {
    pub text_tokens: u64,
    pub image_tokens: u64,
    /// Text, image and the per-part envelope together.
    pub tokens: u64,
    /// Present when the block is an image.
    pub image: Option<ImageCost>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCost {
    pub name: String,
    /// UTF-8 bytes of the serialized definition.
    pub bytes: u64,
    pub tokens: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SectionKind {
    /// Per-request framing.
    Framing,
    /// Path up to and including the anchor: shared with sibling rounds.
    Prefix,
    /// Path after the anchor: this branch's own committed delta.
    Branch,
    /// Blocks this round injects.
    Suffix,
    Tools,
    OutputReserve,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Section {
    pub kind: SectionKind,
    pub tokens: u64,
    /// Items, blocks or tools the section counts.
    pub units: usize,
}

/// What expanding the selected path costs, split at the anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BranchCost {
    /// Items up to and including the anchor.
    pub prefix_tokens: u64,
    /// Committed items this branch adds after the anchor.
    pub delta_tokens: u64,
    /// Blocks this round injects; they become the next delta on commit.
    pub suffix_tokens: u64,
}

impl BranchCost {
    /// Everything this branch adds beyond the shared prefix.
    pub fn incremental(&self) -> u64 {
        self.delta_tokens.saturating_add(self.suffix_tokens)
    }
}

/// Itemized estimate of one request. `sections` sums to `total_tokens`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetReport {
    /// The limits the estimate was made with, after sanitizing.
    pub model: ModelLimits,
    /// One entry per path item, in expanded path order.
    pub items: Vec<ItemCost>,
    /// One entry per checkpoint delta of the path.
    pub segments: Vec<SegmentCost>,
    /// One entry per injected block.
    pub suffix: Vec<BlockCost>,
    /// One entry per tool definition.
    pub tools: Vec<ToolCost>,
    /// Framing, prefix, branch, suffix, tools and output reserve.
    pub sections: Vec<Section>,
    pub branch: BranchCost,
    /// Text tokens of path items and injected blocks.
    pub text_tokens: u64,
    /// Image tokens of path items and injected blocks.
    pub image_tokens: u64,
    /// Tokens of the tool catalog: wire JSON plus per-tool framing.
    pub tool_tokens: u64,
    /// Request, item and part envelope tokens. Tool framing is part of
    /// `tool_tokens`.
    pub overhead_tokens: u64,
    /// Everything the provider reads, before the reserved output.
    pub input_tokens: u64,
    /// Output tokens held back for the response.
    pub reserved_output: u64,
    /// Input plus reserved output.
    pub total_tokens: u64,
    /// Context window the total is compared with.
    pub limit: u64,
    /// `total_tokens - limit`, zero when the request fits. A saturated
    /// `u64::MAX` total is treated as an upper-bound sentinel, so the
    /// fail-closed report may use one token here when the limit is also
    /// `u64::MAX`.
    pub over_tokens: u64,
    /// `total_tokens <= limit`, except that a saturated `u64::MAX` total never
    /// fits a `u64::MAX` context because the exact cost may be larger.
    pub fits: bool,
    /// Substitutions and clamps the estimator had to make.
    pub notes: Vec<String>,
}

/// Resolve the admission status for a saturating token total.
///
/// `u64::MAX` is the estimator's upper-bound sentinel. It cannot be admitted
/// against a max-sized context because the exact total may be larger, even
/// when the representable values compare equal.
pub(crate) fn fit_status(total: u64, limit: u64) -> (u64, bool) {
    let saturated = total == u64::MAX;
    let fits = total <= limit && !(saturated && limit == u64::MAX);
    let over_tokens = if fits {
        0
    } else {
        total.saturating_sub(limit).max(1)
    };
    (over_tokens, fits)
}

impl BudgetReport {
    /// Tokens of one section, zero when the report has no such section.
    pub fn section(&self, kind: SectionKind) -> u64 {
        self.sections
            .iter()
            .find(|s| s.kind == kind)
            .map_or(0, |s| s.tokens)
    }

    /// Tokens no compaction step can free. Compaction only edits the path, so
    /// this is the framing, the injected blocks, the tools and the output reserve.
    pub fn fixed_tokens(&self) -> u64 {
        self.section(SectionKind::Framing)
            .saturating_add(self.section(SectionKind::Suffix))
            .saturating_add(self.section(SectionKind::Tools))
            .saturating_add(self.section(SectionKind::OutputReserve))
    }
}

/// Precomputed cost of one history item within a sanitized [`ModelLimits`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedItemCost {
    pub parts: usize,
    pub text_tokens: u64,
    pub image_tokens: u64,
    pub tokens: u64,
}

/// Precomputed cost of one immutable history checkpoint segment within a
/// sanitized [`ModelLimits`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedSegmentCost {
    pub items: Vec<CachedItemCost>,
    pub text_tokens: u64,
    pub image_tokens: u64,
    pub overhead_tokens: u64,
    pub total_tokens: u64,
}

/// Score the items of one checkpoint delta under an already-sanitized model limit.
pub(crate) fn score_segment_items(items: &[Item], model: &ModelLimits) -> CachedSegmentCost {
    let rule = model.text;
    let mut cached = Vec::with_capacity(items.len());
    let mut text_tokens = 0u64;
    let mut image_tokens = 0u64;
    let mut overhead_tokens = 0u64;
    let mut total_tokens = 0u64;
    for item in items {
        let mut text = 0u64;
        let mut image = 0u64;
        for part in &item.parts {
            match part {
                Part::Text(t) => text = text.saturating_add(rule.text_tokens(t)),
                Part::Image(i) => image = image.saturating_add(model.image_tokens(i)),
            }
        }
        let envelope = rule
            .per_item
            .saturating_add(rule.per_block.saturating_mul(item.parts.len() as u64));
        let tokens = text.saturating_add(image).saturating_add(envelope);
        text_tokens = text_tokens.saturating_add(text);
        image_tokens = image_tokens.saturating_add(image);
        overhead_tokens = overhead_tokens.saturating_add(envelope);
        total_tokens = total_tokens.saturating_add(tokens);
        cached.push(CachedItemCost {
            parts: item.parts.len(),
            text_tokens: text,
            image_tokens: image,
            tokens,
        });
    }
    CachedSegmentCost {
        items: cached,
        text_tokens,
        image_tokens,
        overhead_tokens,
        total_tokens,
    }
}

fn score_tool_value(
    value: &Value,
    name: Option<&str>,
    rule: &TextRule,
    scratch: &mut Vec<u8>,
) -> ToolCost {
    scratch.clear();
    let (bytes, tokens) = if serde_json::to_writer(&mut *scratch, value).is_ok()
        && let Ok(wire) = std::str::from_utf8(scratch)
    {
        let text = rule.text_tokens(wire);
        (wire.len() as u64, rule.per_tool.saturating_add(text))
    } else {
        let wire = value.to_string();
        let text = rule.text_tokens(&wire);
        (wire.len() as u64, rule.per_tool.saturating_add(text))
    };
    let resolved_name = name
        .or_else(|| value["name"].as_str())
        .or_else(|| value["function"]["name"].as_str())
        .unwrap_or_default()
        .to_owned();
    ToolCost {
        name: resolved_name,
        bytes,
        tokens,
    }
}

/// Score a raw slice of tool definitions without cloning their JSON trees.
pub(crate) fn score_tool_values(tools: &[Value], rule: &TextRule) -> (Vec<ToolCost>, u64) {
    let mut out = Vec::with_capacity(tools.len());
    let mut tool_tokens = 0u64;
    let mut scratch = Vec::with_capacity(512);
    for value in tools {
        let cost = score_tool_value(value, None, rule, &mut scratch);
        tool_tokens = tool_tokens.saturating_add(cost.tokens);
        out.push(cost);
    }
    (out, tool_tokens)
}

fn score_tool_shapes(tools: &[ToolShape], rule: &TextRule) -> (Vec<ToolCost>, u64) {
    let mut out = Vec::with_capacity(tools.len());
    let mut tool_tokens = 0u64;
    let mut scratch = Vec::with_capacity(512);
    for tool in tools {
        let cost = score_tool_value(&tool.definition, tool.name(), rule, &mut scratch);
        tool_tokens = tool_tokens.saturating_add(cost.tokens);
        out.push(cost);
    }
    (out, tool_tokens)
}

/// Fixed request parts outside [`RequestShape`] that the host always serializes:
/// top-level protocol instructions and a voice payload appended as its own
/// trailing user message after the ordinary suffix.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RequestExtras<'a> {
    pub instructions: Option<&'a str>,
    pub appended_user_text: Option<&'a str>,
    /// Whether `suffix_parts` already serializes as a trailing user message,
    /// so the appended message needs another per-item envelope.
    pub suffix_message_present: bool,
}

/// Assemble a [`BudgetReport`] from pre-scored path segments, suffix parts and tools.
#[allow(clippy::too_many_arguments)]
pub(crate) fn assemble_report(
    model: ModelLimits,
    mut notes: Vec<String>,
    path_segments: &[(u64, &CachedSegmentCost)],
    anchor: Option<usize>,
    suffix_parts: &[Part],
    tools: Vec<ToolCost>,
    tool_tokens: u64,
    max_output: Option<u64>,
    extras: RequestExtras<'_>,
) -> BudgetReport {
    let rule = model.text;
    let total_items: usize = path_segments.iter().map(|(_, s)| s.items.len()).sum();
    let mut items = Vec::with_capacity(total_items);
    let mut segments = Vec::with_capacity(path_segments.len());
    let mut text_tokens = 0u64;
    let mut image_tokens = 0u64;
    let instructions_tokens = extras.instructions.map_or(0, |text| rule.text_tokens(text));
    let mut overhead_tokens = rule.per_request.saturating_add(instructions_tokens);

    for (index, &(segment_id, seg)) in path_segments.iter().enumerate() {
        let first_item = items.len();
        text_tokens = text_tokens.saturating_add(seg.text_tokens);
        image_tokens = image_tokens.saturating_add(seg.image_tokens);
        overhead_tokens = overhead_tokens.saturating_add(seg.overhead_tokens);
        for item in &seg.items {
            items.push(ItemCost {
                segment: index,
                parts: item.parts,
                text_tokens: item.text_tokens,
                image_tokens: item.image_tokens,
                tokens: item.tokens,
            });
        }
        segments.push(SegmentCost {
            id: segment_id,
            first_item,
            items: items.len() - first_item,
            tokens: seg.total_tokens,
        });
    }

    // The injected blocks become one trailing user message. With no block at
    // all no message is appended, so no message envelope is charged.
    let mut suffix = Vec::with_capacity(suffix_parts.len());
    let mut suffix_tokens = 0u64;
    if !suffix_parts.is_empty() {
        suffix_tokens = rule.per_item;
        overhead_tokens = overhead_tokens.saturating_add(rule.per_item);
    }
    for part in suffix_parts {
        let (text, image, cost) = match part {
            Part::Text(t) => (rule.text_tokens(t), 0, None),
            Part::Image(i) => {
                let tokens = model.image_tokens(i);
                (
                    0,
                    tokens,
                    Some(ImageCost {
                        width: i.width,
                        height: i.height,
                        detail: i.detail,
                        tokens,
                    }),
                )
            }
        };
        let tokens = text.saturating_add(image).saturating_add(rule.per_block);
        text_tokens = text_tokens.saturating_add(text);
        image_tokens = image_tokens.saturating_add(image);
        overhead_tokens = overhead_tokens.saturating_add(rule.per_block);
        suffix_tokens = suffix_tokens.saturating_add(tokens);
        suffix.push(BlockCost {
            text_tokens: text,
            image_tokens: image,
            tokens,
            image: cost,
        });
    }

    // A voice query is appended after assembly as its own user message; the
    // ordinary suffix message already charges one per-item envelope. When the
    // suffix had no real block, the volatile-notice placeholder already
    // charged that envelope and the voice text joins the same message.
    if let Some(text) = extras.appended_user_text {
        let appended_text_tokens = rule.text_tokens(text);
        let envelope = rule.per_block.saturating_add(if extras.suffix_message_present {
            rule.per_item
        } else {
            0
        });
        let appended_tokens = appended_text_tokens.saturating_add(envelope);
        text_tokens = text_tokens.saturating_add(appended_text_tokens);
        overhead_tokens = overhead_tokens.saturating_add(envelope);
        suffix_tokens = suffix_tokens.saturating_add(appended_tokens);
    }

    let anchor = match anchor {
        Some(a) if segments.is_empty() => {
            notes.push(format!("anchor {a} ignored: the path is empty"));
            None
        }
        Some(a) if a >= segments.len() => {
            notes.push(format!(
                "anchor {a} is outside the path of {} segments; clamped to the last segment",
                segments.len()
            ));
            segments.len().checked_sub(1)
        }
        other => other,
    };
    let prefix_items = anchor.map_or(0, |a| segments[..=a].iter().map(|s| s.items).sum());
    let prefix_tokens = anchor.map_or(0, |a| {
        segments[..=a]
            .iter()
            .fold(0u64, |acc, s| acc.saturating_add(s.tokens))
    });
    let path_tokens = segments
        .iter()
        .fold(0u64, |acc, s| acc.saturating_add(s.tokens));

    let input_tokens = overhead_tokens
        .saturating_add(text_tokens)
        .saturating_add(image_tokens)
        .saturating_add(tool_tokens);
    let reserved_output = model.reserved_output(max_output);
    let total_tokens = input_tokens.saturating_add(reserved_output);
    let limit = model.context;
    // Saturating arithmetic deliberately keeps reports representable, but a
    // maxed total is only an upper bound. The shared status helper treats the
    // ambiguous max-context equality as over budget.
    let (over_tokens, fits) = fit_status(total_tokens, limit);
    if total_tokens == u64::MAX {
        notes.push("estimated token total saturated at u64::MAX; request fails closed".to_owned());
    }

    BudgetReport {
        branch: BranchCost {
            prefix_tokens,
            delta_tokens: path_tokens.saturating_sub(prefix_tokens),
            suffix_tokens,
        },
        sections: vec![
            Section {
                kind: SectionKind::Framing,
                tokens: rule.per_request.saturating_add(instructions_tokens),
                units: 1,
            },
            Section {
                kind: SectionKind::Prefix,
                tokens: prefix_tokens,
                units: prefix_items,
            },
            Section {
                kind: SectionKind::Branch,
                tokens: path_tokens.saturating_sub(prefix_tokens),
                units: items.len() - prefix_items,
            },
            Section {
                kind: SectionKind::Suffix,
                tokens: suffix_tokens,
                units: suffix_parts.len(),
            },
            Section {
                kind: SectionKind::Tools,
                tokens: tool_tokens,
                units: tools.len(),
            },
            Section {
                kind: SectionKind::OutputReserve,
                tokens: reserved_output,
                units: 1,
            },
        ],
        items,
        segments,
        suffix,
        tools,
        text_tokens,
        image_tokens,
        tool_tokens,
        overhead_tokens,
        input_tokens,
        reserved_output,
        total_tokens,
        limit,
        over_tokens,
        fits,
        notes,
        model,
    }
}

/// Estimate the cost of `request` under `model`.
pub fn estimate(request: &RequestShape, model: &ModelLimits) -> BudgetReport {
    let (model, notes) = model.sanitized();
    let scored: Vec<CachedSegmentCost> = request
        .path
        .iter()
        .map(|segment| score_segment_items(&segment.items, &model))
        .collect();
    let refs: Vec<(u64, &CachedSegmentCost)> = request
        .path
        .iter()
        .zip(&scored)
        .map(|(segment, cost)| (segment.id, cost))
        .collect();
    let (tools, tool_tokens) = score_tool_shapes(&request.tools, &model.text);
    assemble_report(
        model,
        notes,
        &refs,
        request.anchor,
        &request.suffix,
        tools,
        tool_tokens,
        request.max_output,
        RequestExtras::default(),
    )
}
