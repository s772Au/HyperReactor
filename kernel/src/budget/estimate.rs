//! Estimation of one request against one model. Pure: no request is sent.

use super::{
    limits::ModelLimits,
    shape::{Detail, Part, RequestShape},
};
use serde::{Deserialize, Serialize};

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
    /// `total_tokens - limit`, zero when the request fits.
    pub over_tokens: u64,
    /// `total_tokens <= limit`.
    pub fits: bool,
    /// Substitutions and clamps the estimator had to make.
    pub notes: Vec<String>,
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

/// Estimate the cost of `request` under `model`.
pub fn estimate(request: &RequestShape, model: &ModelLimits) -> BudgetReport {
    let (model, mut notes) = model.sanitized();
    let rule = model.text;
    let mut items = Vec::new();
    let mut segments = Vec::with_capacity(request.path.len());
    let mut text_tokens = 0u64;
    let mut image_tokens = 0u64;
    let mut overhead_tokens = rule.per_request;

    for (index, segment) in request.path.iter().enumerate() {
        let first_item = items.len();
        let mut segment_tokens = 0u64;
        for item in &segment.items {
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
            segment_tokens = segment_tokens.saturating_add(tokens);
            items.push(ItemCost {
                segment: index,
                parts: item.parts.len(),
                text_tokens: text,
                image_tokens: image,
                tokens,
            });
        }
        segments.push(SegmentCost {
            id: segment.id,
            first_item,
            items: items.len() - first_item,
            tokens: segment_tokens,
        });
    }

    // The injected blocks become one trailing user message. With no block at
    // all no message is appended, so no message envelope is charged.
    let mut suffix = Vec::with_capacity(request.suffix.len());
    let mut suffix_tokens = 0u64;
    if !request.suffix.is_empty() {
        suffix_tokens = rule.per_item;
        overhead_tokens = overhead_tokens.saturating_add(rule.per_item);
    }
    for part in &request.suffix {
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

    let mut tools = Vec::with_capacity(request.tools.len());
    let mut tool_tokens = 0u64;
    for tool in &request.tools {
        let wire = tool.wire_json();
        let text = rule.text_tokens(&wire);
        let tokens = rule.per_tool.saturating_add(text);
        tool_tokens = tool_tokens.saturating_add(tokens);
        tools.push(ToolCost {
            name: tool.name().unwrap_or_default().to_owned(),
            bytes: wire.len() as u64,
            tokens,
        });
    }

    let anchor = match request.anchor {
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
    let reserved_output = model.reserved_output(request.max_output);
    let total_tokens = input_tokens.saturating_add(reserved_output);
    let limit = model.context;

    BudgetReport {
        branch: BranchCost {
            prefix_tokens,
            delta_tokens: path_tokens.saturating_sub(prefix_tokens),
            suffix_tokens,
        },
        sections: vec![
            Section {
                kind: SectionKind::Framing,
                tokens: rule.per_request,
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
                units: request.suffix.len(),
            },
            Section {
                kind: SectionKind::Tools,
                tokens: tool_tokens,
                units: request.tools.len(),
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
        over_tokens: total_tokens.saturating_sub(limit),
        fits: total_tokens <= limit,
        notes,
        model,
    }
}
