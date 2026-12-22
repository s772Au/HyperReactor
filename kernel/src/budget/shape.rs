//! Shapes a caller describes before a request exists: the expanded checkpoint
//! path, the blocks a round injects, and the tool catalog. They carry no
//! provider payload and no handles, only what the estimator and the planner
//! need to count and to decide.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Detail level a provider applies to an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Detail {
    Low,
    #[default]
    High,
}

impl Detail {
    /// Older history can omit the hint. Only an explicit low hint reduces cost.
    pub(crate) fn from_image_part(part: &Value) -> Self {
        match part.get("detail").and_then(Value::as_str) {
            Some("low") => Self::Low,
            _ => Self::High,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageShape {
    pub width: u32,
    pub height: u32,
    pub detail: Detail,
    /// A pinned image is never dropped by compaction.
    pub pinned: bool,
}

impl ImageShape {
    pub fn new(width: u32, height: u32, detail: Detail) -> Self {
        Self {
            width,
            height,
            detail,
            pinned: false,
        }
    }

    pub fn pinned(mut self, on: bool) -> Self {
        self.pinned = on;
        self
    }
}

/// One content part of a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Part {
    Text(String),
    Image(ImageShape),
}

impl Part {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    pub fn image(width: u32, height: u32, detail: Detail) -> Self {
        Self::Image(ImageShape::new(width, height, detail))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
    ToolCall,
    ToolResult,
    Other,
}

impl Role {
    /// `history.rs` refuses to remove or replace these.
    pub fn is_protected(self) -> bool {
        matches!(self, Self::System | Self::Developer)
    }

    /// Calls and results must be removed together, or not at all.
    pub fn is_tool(self) -> bool {
        matches!(self, Self::ToolCall | Self::ToolResult)
    }
}

/// One Responses item of the expanded path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub role: Role,
    /// Pairing key of a tool call or its result.
    pub call_id: Option<String>,
    pub parts: Vec<Part>,
    /// Never removed by any compaction step.
    pub pinned: bool,
    /// The ordinary steps may remove this item. An item that is not deletable
    /// is only ever removed by the host rewind.
    pub deletable: bool,
}

impl Item {
    pub fn new(role: Role, parts: Vec<Part>) -> Self {
        Self {
            role,
            call_id: None,
            parts,
            pinned: false,
            deletable: true,
        }
    }

    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self::new(role, vec![Part::text(text)])
    }

    pub fn image(role: Role, width: u32, height: u32, detail: Detail) -> Self {
        Self::new(role, vec![Part::image(width, height, detail)])
    }

    pub fn call(mut self, id: impl Into<String>) -> Self {
        self.call_id = Some(id.into());
        self
    }

    pub fn pinned(mut self, on: bool) -> Self {
        self.pinned = on;
        self
    }

    pub fn deletable(mut self, on: bool) -> Self {
        self.deletable = on;
        self
    }

    pub fn is_protected(&self) -> bool {
        self.role.is_protected()
    }

    pub fn is_tool(&self) -> bool {
        self.role.is_tool()
    }

    pub fn texts(&self) -> impl Iterator<Item = &str> {
        self.parts.iter().filter_map(|part| match part {
            Part::Text(text) => Some(text.as_str()),
            Part::Image(_) => None,
        })
    }

    pub fn images(&self) -> impl Iterator<Item = &ImageShape> {
        self.parts.iter().filter_map(|part| match part {
            Part::Image(image) => Some(image),
            Part::Text(_) => None,
        })
    }

    /// Non-empty text parts joined by one newline each.
    pub fn joined_text(&self) -> String {
        self.texts().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n")
    }
}

/// One checkpoint delta of the path. `id` is the host's checkpoint id.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Segment {
    pub id: u64,
    pub items: Vec<Item>,
}

impl Segment {
    pub fn new(id: u64, items: Vec<Item>) -> Self {
        Self { id, items }
    }
}

/// One entry of the top-level tool catalog, exactly as it would be serialized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolShape {
    pub definition: Value,
}

impl ToolShape {
    pub fn function(name: &str, description: &str, parameters: Value) -> Self {
        Self {
            definition: json!({
                "type": "function",
                "name": name,
                "description": description,
                "parameters": parameters,
            }),
        }
    }

    /// Any other provider shape, for example a tool search entry.
    pub fn raw(definition: Value) -> Self {
        Self { definition }
    }

    pub fn name(&self) -> Option<&str> {
        self.definition["name"]
            .as_str()
            .or_else(|| self.definition["function"]["name"].as_str())
    }

    /// Compact JSON of the definition, the bytes the provider tokenizes.
    pub fn wire_json(&self) -> String {
        self.definition.to_string()
    }
}

/// A request that has not been built: the expanded path of the selected
/// checkpoint, the blocks this round injects after it, the tool catalog and
/// the requested output cap.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RequestShape {
    /// Root first, selected checkpoint last. Each segment is one delta.
    pub path: Vec<Segment>,
    /// Index into `path` of the checkpoint this round started from. Everything
    /// up to it is shared with sibling rounds; everything after it is this
    /// branch's own committed delta. `None` makes the whole path the branch.
    pub anchor: Option<usize>,
    /// Blocks injected as one trailing user message, in order.
    pub suffix: Vec<Part>,
    pub tools: Vec<ToolShape>,
    /// Output cap asked for; `None` reserves the model default.
    pub max_output: Option<u64>,
}

impl RequestShape {
    /// The expanded path as the planner sees it. Edit flags come along.
    pub fn history(&self) -> HistoryShape {
        HistoryShape {
            segments: self.path.clone(),
        }
    }
}

/// The expanded path with the flags compaction needs.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HistoryShape {
    pub segments: Vec<Segment>,
}

impl HistoryShape {
    /// Number of items in the expanded path.
    pub fn len(&self) -> usize {
        self.segments.iter().map(|s| s.items.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Items in path order with the index of the segment they belong to.
    pub fn items(&self) -> impl Iterator<Item = (usize, &Item)> {
        self.segments
            .iter()
            .enumerate()
            .flat_map(|(index, segment)| segment.items.iter().map(move |item| (index, item)))
    }
}
