//! Immutable committed Responses history and a per-dispatch suffix snapshot.
use crate::{
    Decision, Handle, Kernel, Rights, Ring, Turn,
    contract::tg::Exposure,
    entries::Builtin,
    inference::Protocol,
    timing::{Schedule, Timing},
    triggers::{Source, Target},
};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, OnceLock};

/// Descriptive metadata only. Never a list of executable grants.
#[derive(Debug, PartialEq, Eq)]
pub enum ToolSite {
    Core(usize),
    Loaded { item: usize, tool: usize },
    Called(usize),
}
#[derive(Debug, PartialEq, Eq)]
pub struct ToolMention {
    pub name: String,
    pub site: ToolSite,
}

/// An edited prefix may keep or remove an entire tool exchange. Each retained
/// call needs one later result in the same family, even without an archive.
pub(crate) fn has_complete_tool_pairs(items: &[Value]) -> bool {
    let mut open = HashSet::new();
    let mut seen = HashSet::new();
    for item in items {
        let Some(kind) = item["type"].as_str() else {
            continue;
        };
        let (family, reply) = match kind {
            "function_call" | "custom_tool_call" | "tool_search_call" => (kind, false),
            "function_call_output" => ("function_call", true),
            "custom_tool_call_output" => ("custom_tool_call", true),
            "tool_search_output" => ("tool_search_call", true),
            _ => continue,
        };
        let Some(id) = item["call_id"].as_str() else {
            return false;
        };
        let key = (family, id);
        if reply {
            if !open.remove(&key) {
                return false;
            }
        } else if !seen.insert(key) || !open.insert(key) {
            return false;
        }
    }
    open.is_empty()
}

#[test]
fn edited_tool_pairs_require_ids_unique_within_each_family() {
    let call = json!({"type":"function_call","call_id":"a"});
    let result = json!({"type":"function_call_output","call_id":"a"});
    let custom = json!({"type":"custom_tool_call","call_id":"a"});
    let output = json!({"type":"custom_tool_call_output","call_id":"a"});
    assert!(!has_complete_tool_pairs(&[
        json!({"type":"function_call"}),
        json!({"type":"function_call_output"}),
    ]));
    assert!(!has_complete_tool_pairs(&[call.clone(), output.clone()]));
    assert!(!has_complete_tool_pairs(&[result.clone(), call.clone()]));
    assert!(!has_complete_tool_pairs(&[
        call.clone(),
        result.clone(),
        call.clone(),
        result.clone(),
    ]));
    assert!(has_complete_tool_pairs(&[call, custom, output, result]));
}

/// Content-class provenance carried by a synthesized (budget-trimmed) root.
/// It is derived from the labeled source lineage before any item is cut, so
/// the first `save_batch` that persists this self-contained root cannot wash
/// its categories or numeric clearance by seeing `parent = None`.
#[cfg(feature = "sqlite")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PointProvenance {
    pub content_classes: u16,
    pub clearance: i64,
}

/// Host-created from a COMPLETE provider history (including paired tool results).
/// History ACLs and the core schema catalog belong to the trusted host.
#[derive(Debug)]
pub struct CachePoint {
    pub(crate) mentions: OnceLock<Vec<ToolMention>>,
    #[cfg(feature = "sqlite")]
    pub(crate) storage: std::sync::Mutex<Vec<([u8; 16], i64)>>,
    #[cfg(feature = "sqlite")]
    pub(crate) provenance: std::sync::Mutex<Option<PointProvenance>>,
    #[cfg(feature = "sqlite")]
    pub(crate) origin: Option<(Handle, u64, Ring)>,
    pub(crate) parent: Option<Arc<CachePoint>>,
    /// Committed-only values are immutable. Storing shared message values lets an
    /// identical suffix reuse its owned history JSON without copying image URLs;
    /// no caller can obtain `&mut Value` from a CachePoint.
    pub(crate) delta: Vec<Arc<Value>>,
    pub(crate) core: Arc<Vec<Value>>,
    pub(crate) protocol: Protocol,
}
impl CachePoint {
    pub fn committed(
        history: Vec<Value>,
        core: Vec<Value>,
        protocol: Protocol,
    ) -> Option<Arc<Self>> {
        Some(Arc::new(Self {
            mentions: OnceLock::new(),
            #[cfg(feature = "sqlite")]
            storage: Default::default(),
            #[cfg(feature = "sqlite")]
            provenance: Default::default(),
            #[cfg(feature = "sqlite")]
            origin: None,
            parent: None,
            delta: history.into_iter().map(Arc::new).collect(),
            core: Arc::new(core),
            protocol,
        }))
    }

    /// Content-class/clearance provenance of a synthetic trimmed root, if any.
    #[cfg(feature = "sqlite")]
    pub(crate) fn inherited_provenance(&self) -> Option<PointProvenance> {
        *self
            .provenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn parent(&self) -> Option<&Arc<Self>> {
        self.parent.as_ref()
    }
    pub fn items(&self) -> impl Iterator<Item = &Value> {
        let mut path = Vec::new();
        let mut current = Some(self);
        while let Some(p) = current {
            path.push(&p.delta);
            current = p.parent.as_deref();
        }
        path.into_iter()
            .rev()
            .flat_map(|delta| delta.iter().map(Arc::as_ref))
    }

    /// Optional local index for structured Responses events. The hot request
    /// path never reads or builds it. Do not infer tools from free text.
    pub fn tool_mentions(&self) -> &[ToolMention] {
        self.mentions.get_or_init(|| {
            let mut out = Vec::new();
            let mut note = |v: &Value, site| {
                if let Some(name) = v["name"]
                    .as_str()
                    .or_else(|| v["function"]["name"].as_str())
                    .or_else(|| (v["type"] == "tool_search").then_some("tool_search"))
                {
                    out.push(ToolMention {
                        name: name.to_owned(),
                        site,
                    });
                }
            };
            for (i, tool) in self.core.iter().enumerate() {
                note(tool, ToolSite::Core(i));
            }
            for (i, v) in self.items().enumerate() {
                match v["type"].as_str() {
                    Some("tool_search_output") => {
                        if let Some(tools) = v["tools"].as_array() {
                            for (j, tool) in tools.iter().enumerate() {
                                note(tool, ToolSite::Loaded { item: i, tool: j });
                            }
                        }
                    }
                    Some("function_call" | "custom_tool_call") => note(v, ToolSite::Called(i)),
                    _ => {}
                }
            }
            out
        })
    }
}
impl Drop for CachePoint {
    fn drop(&mut self) {
        // Long-running loops can leave a deep unshared chain.
        let mut next = self.parent.take();
        while let Some(parent) = next.and_then(Arc::into_inner) {
            let mut parent = parent;
            next = parent.parent.take();
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Frames,
    Audio,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Feed {
    pub id: u32,
    pub kind: Kind,
    pub pre_roll_us: u64,
}
/// The host resolves a whitelisted program output or a time-ordered frame series.
pub enum Sample {
    Text(String),
    Images(Vec<String>),
    /// Pre-rolled frames of a `video` block.
    Video(Vec<String>),
    /// Audio clips prepared for an `audio` block.
    Audio(Vec<String>),
    /// A feed that could not be prepared: the note is rendered in place.
    Missing(String),
}

// Move prepared media and the complete content array into the outgoing JSON.
// Interpolating them in json! would serialize the same large strings again.
pub(crate) fn image_part(url: String) -> Value {
    let mut part = json!({"type":"input_image"});
    part["image_url"] = Value::String(url);
    part
}

/// Host-owned, archive/history-only marker on an `input_image` part. It is
/// never part of the provider input schema: `request_with_renewal` strips it
/// from the owned provider copy, and live request suffix parts stay clean.
pub(crate) const PINNED_IMAGE_FIELD: &str = "pinned";

/// Whether a committed history image is a pinned keyframe. Missing/false/other
/// (old histories) is unpinned; only the literal boolean true pins.
pub(crate) fn image_pinned(part: &Value) -> bool {
    part.get(PINNED_IMAGE_FIELD).and_then(Value::as_bool) == Some(true)
}

/// Build an archive/history image part carrying the explicit pinned identity.
/// Unpinned images keep the old wire-compatible shape (the marker is omitted).
pub(crate) fn history_image_part(url: String, pinned: bool) -> Value {
    let mut part = image_part(url);
    if pinned {
        part[PINNED_IMAGE_FIELD] = Value::Bool(true);
    }
    part
}

/// Strip host-only image metadata from the owned provider request copy. The
/// stored CachePoint/history values are untouched because prompt assembly hands
/// us owned clones; the provider never sees `pinned`.
pub(crate) fn strip_host_only_image_fields(input: &mut Value) {
    let Value::Array(items) = input else { return; };
    for item in items {
        strip_host_only_image_fields_from_item(item);
    }
}

/// The same normalisation for one owned history item. `request_cache` keeps
/// history per item, so its provider-copy shadow values use this entry point;
/// the array form above remains the single definition for a whole request.
pub(crate) fn strip_host_only_image_fields_from_item(item: &mut Value) {
    let Some(content) = item.get_mut("content").and_then(Value::as_array_mut) else { return; };
    for part in content {
        if part.get("type").and_then(Value::as_str) != Some("input_image") { continue; }
        if let Some(map) = part.as_object_mut() { map.remove(PINNED_IMAGE_FIELD); }
    }
}

pub(crate) fn audio_part(url: String) -> Value {
    let mut part = json!({"type":"input_audio"});
    part["audio_url"] = Value::String(url);
    part
}

pub(crate) fn user_message(content: Vec<Value>) -> Value {
    let mut item = json!({"role":"user"});
    item["content"] = Value::Array(content);
    item
}

#[derive(Debug, Clone)]
pub enum Offer {
    Symbol {
        code: char,
        action: crate::tools::Action,
        label: String,
    },
    /// A character bound by the host to a published macro version. The host
    /// turns its output into a macro invocation; the kernel's own symbol
    /// decoder never turns it into a device action.
    SymbolMacro {
        code: char,
        id: String,
        version: u32,
        label: String,
        rights: Rights,
    },
    Direct(Builtin),
    Macro {
        id: u32,
        method: Builtin,
        label: String,
    },
}
#[derive(Debug, Clone)]
pub enum Block {
    Text(String),
    Feed(Feed),
    Timing,
    Tools(Vec<Offer>),
}
/// The management grammar the current request advertises. It is derived from
/// the Ring policy and the host's management switch, never from history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TgGrammar {
    /// Ring 0, or Ring 1 with the host's complete grammar turned on.
    Full,
    /// Ring 1's default exposure: the management subset it may use.
    RingDefault,
    /// Ring 2, or a legacy Ring 1 without management: renewal only.
    RenewOnly,
}
#[derive(Debug, Clone)]
pub struct Recipe {
    pub(crate) routes: Vec<(String, Handle)>,
    pub(crate) advanced_tg: bool,
    /// Host-locked Ring 2 pure-macro tier: no core/tail tools, no tg, no
    /// direct action offers; only host-bound macro characters survive.
    pub(crate) macro_only: bool,
    /// The grammar the request advertises now.
    pub(crate) tg_grammar: TgGrammar,
    /// The grammar of the Ring without the host's management switch.
    pub(crate) tg_base: TgGrammar,
    search_enabled: bool,
    pub(crate) point: Arc<CachePoint>,
    pub(crate) blocks: Vec<Block>,
    /// Whether the request carries the core tool catalog of the prefix.
    pub(crate) core_tools: bool,
    /// Core tools the host had a handler for when the instance was bound. A
    /// prefix that still carries an older or wider catalog is filtered to it,
    /// so a historical tool definition never becomes a current tool again.
    pub(crate) core_allowed: Option<Arc<BTreeSet<String>>>,
    /// Dynamic algorithm names shown in the track schema for this round:
    /// enabled and host-attached algorithms visible to the caller. None leaves
    /// the prefix's default (the two builtin names) untouched for old recipes.
    pub(crate) track_algorithms: Option<Arc<Vec<String>>>,
    /// Device action schemas the configuration actually offers through its
    /// `tools` blocks and its `output.actions` boundary. The core catalog never
    /// declares an action this round could not be allowed to execute.
    pub(crate) menu_actions: Vec<String>,
    /// The history node the prefix was taken from, when it was taken from
    /// one. A prefix that descends from it keeps the node; a host that
    /// retargets the instance to an unrelated prefix clears it.
    pub(crate) anchor_node: Option<i64>,
    /// A prefix a parked replacement retargets to once it takes effect: the
    /// `context.anchor` text it was resolved for, the prefix itself and the
    /// node it was taken from. The rounds in flight keep the recipe they were
    /// emitted with; `rebind` consumes this when the new configuration
    /// becomes effective.
    pub(crate) pending_anchor: Option<(String, Arc<CachePoint>, i64)>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum BuildError {
    Denied,
    MissingInput,
    WrongKind,
    UnsupportedAudio,
}
/// Why a configuration cannot be bound to a prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindError {
    /// The prefix speaks another protocol than the configuration asks for.
    Protocol,
    /// An offer of the configuration does not fit the protocol of the prefix.
    Offers,
    /// A capture feed id uses the bit that keeps capture feeds apart from the
    /// positions of input blocks.
    FeedId(u32),
    /// A Symbols Trigger names a tail tool that is not in the host catalog.
    UnknownTool(String),
    /// Two offers of one Symbols Trigger bind the same character.
    DuplicateSymbol(char),
    /// A Symbols Trigger names a catalog entry that is not a symbol offer.
    UnsupportedSymbol(String),
    /// A Symbols Trigger declares no bound symbol at all.
    NoSymbols,
    /// Every symbol of the Trigger needs a right the Trigger does not hold.
    NoUsableSymbol,
    /// A static symbol maps to an action the host cannot express as an effect.
    UnsupportedAction(String),
    /// A macro character can only be bound to a live Symbols LLM Trigger.
    NotSymbolsTrigger,
}
impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol => f.write_str("the prefix speaks another protocol"),
            Self::Offers => f.write_str("an offer does not fit the protocol of the prefix"),
            Self::FeedId(id) => write!(
                f,
                "capture feed id {id} uses the bit reserved for block positions"
            ),
            Self::UnknownTool(name) => {
                write!(f, "a Symbols Trigger names unknown tail tool `{name}`")
            }
            Self::DuplicateSymbol(code) => {
                write!(f, "symbol `{code}` is bound more than once for this Trigger")
            }
            Self::UnsupportedSymbol(name) => {
                write!(
                    f,
                    "tail tool `{name}` is not a symbol mapping and cannot be used with the symbols protocol"
                )
            }
            Self::NoSymbols => {
                f.write_str("a Symbols Trigger binds no symbol; add a symbol to its input tools")
            }
            Self::NoUsableSymbol => {
                f.write_str("no symbol of this Trigger is usable with the rights it holds")
            }
            Self::UnsupportedAction(name) => {
                write!(f, "symbol `{name}` maps to an action this host cannot express")
            }
            Self::NotSymbolsTrigger => {
                f.write_str("the macro binding target is not a live Symbols LLM Trigger")
            }
        }
    }
}
impl std::error::Error for BindError {}
impl Recipe {
    pub(crate) fn offers_tg(&self) -> bool {
        !self.macro_only
            && self.core_tools
            && self.routes.is_empty()
            && self.protocol() == Protocol::Functions
            && self
                .point
                .core
                .iter()
            .any(|tool| tool["type"] == "function" && tool["name"] == "tg")
    }
    /// Whether the current round's actual Functions core menu offers `view`.
    /// It applies the same filters as `request_tools`: protocol Functions,
    /// `input.tools.core=true`, the prefix catalog containing the tool and the
    /// live core allow-list (view.enabled plus the kernel VIEW right). Tail
    /// names cannot add a core tool: an unknown tail name is not an offer.
    pub(crate) fn offers_view(&self) -> bool {
        self.protocol() == Protocol::Functions
            && self
                .request_tools(false)
                .iter()
                .any(|tool| tool["type"] == "function" && tool["name"] == "view")
    }
    /// Whether this actual round Functions core menu offers trace. Trace is
    /// opt-in at the host, only installed in the prefix catalog when the
    /// Trigger was rendered with the trace capability, and excluded for Ring 2
    /// by the core allow-list.
    pub(crate) fn offers_trace(&self) -> bool {
        self.protocol() == Protocol::Functions
            && self
                .request_tools(false)
                .iter()
                .any(|tool| tool["type"] == "function" && tool["name"] == "trace")
    }
    pub(crate) fn symbol(&self, c: char) -> Option<crate::tools::Action> {
        self.offers().find_map(|o| match o {
            Offer::Symbol { code, action, .. } if *code == c => Some(action.clone()),
            _ => None,
        })
    }
    pub(crate) fn protocol(&self) -> Protocol {
        self.point.protocol
    }
    /// The tool catalog the current request carries: the prefix's catalog when
    /// the configuration asks for core tools, the grammar its exposure allows,
    /// and provider tool search only when the host checked it.
    pub(crate) fn request_tools(&self, search_allowed: bool) -> Vec<Value> {
        self.request_tools_where(search_allowed, |_, _| true)
    }
    fn request_tools_where(
        &self,
        search_allowed: bool,
        include: impl Fn(&Value, Option<Builtin>) -> bool,
    ) -> Vec<Value> {
        if self.macro_only || !self.core_tools {
            return Vec::new();
        }
        // A historical catalog can be much wider than this round. Filter by
        // reference and allocate only the schemas actually sent, in prefix order.
        let mut tools = Vec::new();
        for tool in self.point.core.iter() {
            let name = tool["name"].as_str();
            let search = tool["type"] == "tool_search" || name == Some("tool_search");
            if search {
                if !search_allowed {
                    continue;
                }
            } else if let Some(allowed) = &self.core_allowed
                && !name.is_some_and(|n| allowed.contains(n))
            {
                continue;
            }
            let name_str = name.unwrap_or_default();
            let entries = action_entries(name_str);
            if !entries.is_empty() && !self.menu_actions.iter().any(|n| n == name_str) {
                continue;
            }
            // Old committed catalogs contain a one-endpoint placeholder.
            // Do not advertise it, or mutate that prefix into a new schema.
            if name_str == "drag" && self.protocol() == Protocol::Functions {
                let fields = &tool["parameters"]["properties"];
                if fields.get("to_x").is_none() || fields.get("to_y").is_none()
                    || (fields.get("id").is_none()
                        && (fields.get("from_x").is_none() || fields.get("from_y").is_none()))
                {
                    continue;
                }
            }
            match entries {
                [] if include(tool, None) => {}
                [entry] if include(tool, Some(*entry)) => {}
                // A shared name only proves that at least one form was offered.
                // Filter each entry before exposing its parameters.
                [object, point] => {
                    let offered = |entry| self.allows_direct(entry) && include(tool, Some(entry));
                    if let Some(schema) = crate::host::assembly::with_action_targets(
                        tool, offered(*object), offered(*point),
                    ) {
                        tools.push(schema);
                    }
                    continue;
                }
                _ => continue,
            }
            if name == Some("track") && self.protocol() == Protocol::Functions {
                let mut cloned = tool.clone();
                if let Some(names) = &self.track_algorithms {
                    cloned = crate::host::assembly::with_track_algorithms(cloned, names);
                }
                tools.push(cloned);
                continue;
            }
            if name == Some("tg")
                && self.protocol() == Protocol::Functions
                && tool["type"] == "function"
            {
                tools.push(match self.tg_grammar {
                    TgGrammar::Full => tool.clone(),
                    TgGrammar::RenewOnly => json!({
                        "type": "function",
                        "name": "tg",
                        "description": "Renew this trigger.",
                        "parameters": {
                            "type": "object",
                            "properties": {"cmd": {"type": "string", "enum": ["+"]}},
                            "required": ["cmd"],
                            "additionalProperties": false,
                        },
                    }),
                    TgGrammar::RingDefault => crate::harness::schema_for(Exposure::for_ring(
                        crate::contract::config::Ring::Supervisor,
                    )),
                });
            } else {
                tools.push(tool.clone());
            }
        }
        tools
    }
    fn offers(&self) -> impl Iterator<Item = &Offer> {
        self.blocks
            .iter()
            .filter_map(|b| {
                if let Block::Tools(v) = b {
                    Some(v)
                } else {
                    None
                }
            })
            .flatten()
    }

    /// Replace this round's configured capture feeds with one ephemeral view
    /// feed. The slot's bound recipe is never mutated: the caller owns a
    /// per-round `Arc` and `Arc::make_mut` clones it first. The view takes the
    /// place of the first capture feed in the suffix; when the configuration
    /// declared no capture feed it is appended after the configured blocks.
    pub(crate) fn replace_capture_feeds_with_view(&mut self, pre_roll_us: u64) {
        let feed = Block::Feed(Feed {
            id: VIEW_FEED_ID | CAPTURE_FEED_ID_OFFSET,
            kind: Kind::Frames,
            pre_roll_us,
        });
        let mut blocks = Vec::with_capacity(self.blocks.len() + 1);
        let mut placed = false;
        for block in self.blocks.drain(..) {
            let id = match &block {
                Block::Feed(feed) => Some(feed.id),
                _ => None,
            };
            if id.is_some_and(|id| id & CAPTURE_FEED_ID_OFFSET != 0) {
                if !placed {
                    blocks.push(feed.clone());
                    placed = true;
                }
                continue;
            }
            blocks.push(block);
        }
        if !placed {
            blocks.push(feed);
        }
        self.blocks = blocks;
    }
    pub(crate) fn allows_direct(&self, b: Builtin) -> bool {
        self.offers().any(|o| matches!(o,Offer::Direct(m) if *m==b))
    }
    pub(crate) fn allows_macro(&self, n: u32, b: Builtin) -> bool {
        self.offers()
            .any(|o| matches!(o,Offer::Macro{id,method,..} if *id==n && *method==b))
    }
    /// Whether every offer fits the protocol of the prefix.
    fn offers_fit(&self) -> bool {
        let mut ids = Vec::new();
        for offer in self.offers() {
            match offer {
                Offer::Symbol { code, .. } => {
                    if self.protocol() != Protocol::Symbols
                        || !code.is_ascii_alphanumeric()
                        || ids.contains(&(*code as u32))
                    {
                        return false;
                    }
                    ids.push(*code as u32);
                }
                Offer::SymbolMacro { code, .. } => {
                    if self.protocol() != Protocol::Symbols
                        || !code.is_ascii_alphanumeric()
                        || ids.contains(&(*code as u32))
                    {
                        return false;
                    }
                    ids.push(*code as u32);
                }
                Offer::Direct(_) if self.protocol() == Protocol::Symbols => return false,
                Offer::Macro { id, .. } => {
                    if self.protocol() != Protocol::Compact || ids.contains(id) {
                        return false;
                    }
                    ids.push(*id);
                }
                Offer::Direct(b)
                    if self.protocol() == Protocol::Compact
                        && !matches!(b, Builtin::Click | Builtin::Speak) =>
                {
                    return false;
                }
                _ => {}
            }
        }
        true
    }
}

fn action_allowed(slot: &crate::Slot, turn: &Turn, entry: Builtin) -> bool {
    slot.rights.contains(entry.rights()) && slot.blocked & entry.bit() == 0
        && turn.config().is_none_or(|c| entry.allowed_output(&c.output.actions))
}

fn action_entries(tool: &str) -> &'static [Builtin] {
    match tool {
        "click" => &[Builtin::Click],
        "dblclick" => &[Builtin::DblClick],
        "move" => &[Builtin::Move],
        "drag" => &[Builtin::Drag],
        "scroll" => &[Builtin::Scroll, Builtin::ScrollAt],
        "hover" => &[Builtin::Hover],
        "fill" => &[Builtin::Type, Builtin::FillAt],
        "press" => &[Builtin::Press],
        "key_down" | "hold_key" => &[Builtin::HoldKey],
        "key_up" => &[Builtin::KeyUp],
        "hold_button" => &[Builtin::HoldButton],
        "focus" => &[Builtin::Focus],
        "virtual_click" => &[Builtin::VirtualClick],
        "speak" => &[Builtin::Speak],
        "display" => &[Builtin::Display],
        "announce" => &[Builtin::Announce],
        "capture" => &[Builtin::Capture],
        _ => &[],
    }
}

fn builtin_core_names(builtin: Builtin) -> &'static [&'static str] {
    match builtin {
        Builtin::Click => &["click"],
        Builtin::DblClick => &["dblclick"],
        Builtin::Move => &["move"],
        Builtin::Drag => &["drag"],
        Builtin::Scroll => &["scroll"],
        Builtin::Hover => &["hover"],
        Builtin::Type => &["fill"],
        Builtin::Press => &["press"],
        Builtin::HoldKey => &["key_down", "hold_key"],
        Builtin::KeyUp => &["key_up"],
        Builtin::HoldButton => &["hold_button"],
        Builtin::Focus => &["focus"],
        Builtin::VirtualClick => &["virtual_click"],
        Builtin::Speak => &["speak"],
        Builtin::Display => &["display"],
        Builtin::Announce => &["announce"],
        Builtin::Capture => &["capture"],
        Builtin::FillAt => &["fill"],
        Builtin::ScrollAt => &["scroll"],
        _ => &[],
    }
}

fn menu_actions(blocks: &[Block], output_actions: &[String]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for block in blocks {
        let Block::Tools(offers) = block else {
            continue;
        };
        for offer in offers {
            let Offer::Direct(builtin) = offer else {
                continue;
            };
            if !builtin.allowed_output(output_actions) {
                continue;
            }
            for name in builtin_core_names(*builtin) {
                // These are two distinct Functions names for one kernel entry.
                if *builtin == Builtin::HoldKey && !output_actions.is_empty()
                    && !output_actions.iter().any(|op| op == name)
                {
                    continue;
                }
                if !names.iter().any(|n| n == name) {
                    names.push((*name).to_owned());
                }
            }
        }
    }
    names
}
impl Turn {
    /// Use only on a successfully collected compact stream.
    pub fn compact_decision(&self) -> Option<Decision> {
        (self.profile().protocol != Protocol::Functions).then_some(if self.renew_requested {
            Decision::Renew
        } else {
            Decision::Silent
        })
    }
}
impl Kernel {
    /// Trusted host only. Select a readable checkpoint for FUTURE dispatches.
    /// A prefix that still descends from the one it replaces keeps the node
    /// it was taken from; any other prefix has no node, unless the host says
    /// which node it reloaded with [`Kernel::retarget_prompt_from`].
    pub fn retarget_prompt(&mut self, h: Handle, point: Arc<CachePoint>) -> bool {
        self.retarget(h, point, None)
    }
    /// `retarget_prompt` with the history node the prefix was taken from.
    /// A host that reloads a prefix from a node passes that node here when
    /// the archive cannot show the lineage of the prefix by itself. `None`
    /// records that the prefix has no node.
    pub fn retarget_prompt_from(
        &mut self,
        h: Handle,
        point: Arc<CachePoint>,
        node: Option<i64>,
    ) -> bool {
        self.retarget(h, point, Some(node))
    }
    fn retarget(
        &mut self,
        h: Handle,
        point: Arc<CachePoint>,
        node: Option<Option<i64>>,
    ) -> bool {
        let Some(recipe) = self.lookup(h).and_then(|s| s.recipe.as_ref()) else {
            return false;
        };
        if recipe.protocol() != point.protocol || !self.permits(h, Rights::FIRE) {
            return false;
        }
        let mut current = Some(&point);
        let descends = std::iter::from_fn(|| {
            let p = current?;
            current = p.parent();
            Some(p)
        })
        .any(|p| Arc::ptr_eq(p, &recipe.point));
        let recorded = recipe.anchor_node;
        let recipe = self.slots[h.slot].recipe.as_mut().unwrap();
        let recipe = Arc::make_mut(recipe);
        recipe.point = point;
        recipe.anchor_node = match node {
            Some(node) => node,
            None if descends => recorded,
            None => None,
        };
        true
    }

    /// Host supplies the actual suffix and complete provider output including
    /// paired tool results. Never rebuild a past suffix from live feeds.
    pub fn commit_branch(&mut self, t: &mut Turn, delta: Vec<Value>) -> Option<Arc<CachePoint>> {
        let shared = delta.into_iter().map(Arc::new).collect();
        let point = self.commit_branch_deferred_shared(t, shared)?;
        self.activate_staged_children(t, &point);
        Some(point)
    }
    /// Commit with values that may be shared immutable history messages. The
    /// CachePoint only ever exposes `&Value`; archive serialization reads the
    /// same bytes and loaded points materialize independent Arcs on readback.
    pub(crate) fn commit_branch_deferred_shared(&mut self, t: &mut Turn, delta: Vec<Arc<Value>>) -> Option<Arc<CachePoint>> {
        if !t.collected || !self.permits(t.source, Rights::COMMIT) || delta.is_empty() {
            return None;
        }
        let p = &t.recipe.as_ref()?.point;
        t.collected = false;
        Some(Arc::new(CachePoint {
            #[cfg(feature = "sqlite")]
            storage: Default::default(),
            #[cfg(feature = "sqlite")]
            provenance: Default::default(),
            #[cfg(feature = "sqlite")]
            origin: Some((t.source, t.sequence, t.ring)),
            parent: Some(p.clone()),
            delta,
            core: p.core.clone(),
            protocol: p.protocol,
            mentions: OnceLock::new(),
        }))
    }
    /// Host-only second half: bind waiting staged children to the accepted
    /// point. Leaving them awaiting until here makes an archive handoff error
    /// follow the ordinary failed-turn path, which retires them with `None`.
    pub(crate) fn activate_staged_children(&mut self, t: &mut Turn, point: &Arc<CachePoint>) {
        if t.staged {
            self.resolve_children(t, Some(point));
            t.staged = false;
        }
    }
    /// Host-only. Bind once per generation while no turns are active.
    pub fn bind_prompt(&mut self, h: Handle, point: Arc<CachePoint>, blocks: Vec<Block>) -> bool {
        self.bind_checked(h, point, blocks, false)
    }
    /// Explicit host override for any ring using native functions.
    pub fn bind_search_prompt(
        &mut self,
        h: Handle,
        point: Arc<CachePoint>,
        blocks: Vec<Block>,
    ) -> bool {
        self.bind_checked(h, point, blocks, true)
    }
    /// Check before honoring a provider's client-side tool search request.
    /// The host must additionally authorize every catalog entry it returns.
    pub fn can_search_tools(&self, t: &Turn) -> bool {
        t.target() == Target::Llm
            && self.can_execute(t)
            && self.lookup(t.source()).is_some()
            && t.recipe.as_ref().is_some_and(|r| r.search_enabled)
    }
    /// Answer only from the same filtered Functions menu as the actual
    /// request. Search never grants execution or trusts provider schemas.
    pub(crate) fn search_tail(&self, turn: &Turn, query: &str) -> Option<Vec<Value>> {
        let recipe = turn.recipe.as_ref()?;
        let slot = self.lookup(turn.source())?;
        if !self.can_search_tools(turn) || !recipe.core_tools || recipe.macro_only
            || turn.executor_only() || !slot.recipe.as_ref()?.search_enabled
        {
            return None;
        }
        let tail = &turn.config()?.input.tools.tail;
        let live_tail = &slot.config.as_ref()?.input.tools.tail;
        let terms: Vec<_> = query.split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|word| !word.is_empty()).collect();
        Some(recipe.request_tools_where(false, |tool, entry| {
            let Some(entry) = entry else { return false };
            let Some(name) = tool["name"].as_str() else { return false };
            tool["type"] == "function" && action_allowed(slot, turn, entry)
                && tail.iter().any(|n| n == entry.name())
                && live_tail.iter().any(|n| n == entry.name())
                && terms.iter().any(|word| word.eq_ignore_ascii_case(name)
                    || word.eq_ignore_ascii_case(entry.name()))
        }))
    }

    fn bind_checked(
        &mut self,
        h: Handle,
        point: Arc<CachePoint>,
        blocks: Vec<Block>,
        opt_in: bool,
    ) -> bool {
        if self.target(h) != Some(Target::Llm) {
            return false;
        }
        let slot = &mut self.slots[h.slot];
        let allowed = opt_in || slot.ring == Ring::System;
        let search_enabled = allowed && slot.inference.protocol == Protocol::Functions;
        if opt_in && !search_enabled {
            return false;
        }
        if slot.active != 0 || slot.recipe.is_some() || slot.inference.protocol != point.protocol {
            return false;
        }
        let offered_actions = menu_actions(&blocks, &[]);
        let recipe = Recipe {
            routes: vec![],
            advanced_tg: slot.ring == Ring::System,
            macro_only: false,
            tg_grammar: if slot.ring == Ring::System {
                TgGrammar::Full
            } else {
                TgGrammar::RenewOnly
            },
            tg_base: if slot.ring == Ring::System {
                TgGrammar::Full
            } else {
                TgGrammar::RenewOnly
            },
            point,
            blocks,
            search_enabled,
            core_tools: true,
            core_allowed: None,
            track_algorithms: None,
            menu_actions: offered_actions,
            anchor_node: None,
            pending_anchor: None,
        };
        if !recipe.offers_fit() {
            return false;
        }
        slot.recipe = Some(Arc::new(recipe));
        true
    }
    /// Bind the prompt of a contract-configured model instance from its
    /// configuration: the input blocks, the capture feeds and the tail tools.
    /// The host supplies only the immutable prefix.
    pub fn bind_config_prompt(&mut self, h: Handle, point: Arc<CachePoint>) -> bool {
        if self.target(h) != Some(Target::Llm) {
            return false;
        }
        let Some(config) = self.lookup(h).and_then(|s| s.config.clone()) else {
            return false;
        };
        let slot = &self.slots[h.slot];
        if slot.active != 0 || slot.recipe.is_some() {
            return false;
        }
        if self.check_config_binding(&config, &point).is_err() {
            return false;
        }
        self.install_config_prompt(h, point);
        true
    }
    /// Bind a model configuration to a prefix under the core tool names the
    /// host currently has handlers for. The current request and every later
    /// one derived from this recipe never advertise another core tool, even
    /// when an older prefix still carries its definition.
    pub fn bind_config_prompt_with_core(
        &mut self,
        h: Handle,
        point: Arc<CachePoint>,
        allowed: Arc<BTreeSet<String>>,
    ) -> bool {
        if !self.bind_config_prompt(h, point) {
            return false;
        }
        if let Some(recipe) = self.slots[h.slot].recipe.as_mut() {
            Arc::make_mut(recipe).core_allowed = Some(allowed);
        }
        true
    }
    /// Bind a checked configuration to a fresh slot. Nothing here can fail.
    pub(crate) fn install_config_prompt(&mut self, h: Handle, point: Arc<CachePoint>) {
        let config = self.slots[h.slot]
            .config
            .clone()
            .expect("a contract-configured slot");
        let blocks = self.blocks_of(&config);
        let core_allowed = self.core_filter.clone();
        let offered_actions = menu_actions(&blocks, &config.output.actions);
        let slot = &mut self.slots[h.slot];
        let search_enabled = config.inference.tool_search == crate::contract::config::ToolSearch::On
            && slot.inference.protocol == Protocol::Functions;
        let tg_base = match slot.ring {
            Ring::System => TgGrammar::Full,
            Ring::Supervisor => TgGrammar::RingDefault,
            Ring::Reactor => TgGrammar::RenewOnly,
        };
        slot.recipe = Some(Arc::new(Recipe {
            routes: vec![],
            advanced_tg: slot.ring == Ring::System,
            macro_only: false,
            tg_grammar: tg_base,
            tg_base,
            point,
            blocks,
            search_enabled,
            core_tools: config.input.tools.core,
            core_allowed,
            track_algorithms: None,
            menu_actions: offered_actions,
            anchor_node: None,
            pending_anchor: None,
        }));
    }
    /// Whether a fresh slot could bind this configuration to this prefix: the
    /// protocols agree and every offer fits. The harness checks this before it
    /// creates an instance, so that a refused `new` leaves no slot behind.
    pub(crate) fn can_bind_config_prompt(
        &self,
        config: &crate::contract::TriggerConfig,
        point: &Arc<CachePoint>,
    ) -> bool {
        self.check_config_binding(config, point).is_ok()
    }
    /// Everything that could keep a configuration from binding to a prefix.
    pub fn check_config_binding(
        &self,
        config: &crate::contract::TriggerConfig,
        point: &Arc<CachePoint>,
    ) -> Result<(), BindError> {
        use crate::contract::config::Protocol as ConfigProtocol;
        if let Some(feed) = config
            .capture
            .feeds
            .iter()
            .find(|feed| feed.id & CAPTURE_FEED_ID_OFFSET != 0)
        {
            return Err(BindError::FeedId(feed.id));
        }
        let protocol = match config.inference.protocol {
            ConfigProtocol::Functions => Protocol::Functions,
            ConfigProtocol::Compact => Protocol::Compact,
            ConfigProtocol::Symbols => Protocol::Symbols,
        };
        if protocol != point.protocol {
            return Err(BindError::Protocol);
        }
        self.symbol_offers_for(config)?;
        let recipe = Recipe {
            routes: vec![],
            advanced_tg: false,
            macro_only: false,
            tg_grammar: TgGrammar::RenewOnly,
            tg_base: TgGrammar::RenewOnly,
            point: point.clone(),
            blocks: self.blocks_of(config),
            search_enabled: false,
            core_tools: config.input.tools.core,
            core_allowed: None,
            track_algorithms: None,
            menu_actions: Vec::new(),
            anchor_node: None,
            pending_anchor: None,
        };
        if recipe.offers_fit() {
            Ok(())
        } else {
            Err(BindError::Offers)
        }
    }
    /// Authorize every catalog entry a configuration selects and return the
    /// symbol offers of a Symbols Trigger. Used by the host at registration.
    pub fn config_symbol_offers(
        &self,
        config: &crate::contract::TriggerConfig,
    ) -> Result<Vec<(String, Offer)>, BindError> {
        self.symbol_offers_for(config)
    }
    /// Compute the blocks a symbol-macro refresh would install without
    /// touching the live recipe. A conflict with a static symbol (or with
    /// another macro character) is reported before anything changes.
    fn proposed_symbol_macro_blocks(
        &self,
        h: Handle,
        offers: &[Offer],
    ) -> Result<Vec<Block>, BindError> {
        if self.target(h) != Some(Target::Llm) || self.lookup(h).is_none() {
            return Err(BindError::NotSymbolsTrigger);
        }
        if offers
            .iter()
            .any(|o| !matches!(o, Offer::SymbolMacro { .. }))
        {
            return Err(BindError::NotSymbolsTrigger);
        }
        let mut codes: Vec<char> = Vec::new();
        for offer in offers {
            if let Offer::SymbolMacro { code, .. } = offer {
                if !code.is_ascii_alphanumeric() {
                    return Err(BindError::UnsupportedSymbol(code.to_string()));
                }
                if codes.contains(code) {
                    return Err(BindError::DuplicateSymbol(*code));
                }
                codes.push(*code);
            }
        }
        let Some(recipe) = self.lookup(h).and_then(|slot| slot.recipe.as_ref()) else {
            return Err(BindError::NotSymbolsTrigger);
        };
        if recipe.protocol() != Protocol::Symbols {
            return Err(BindError::NotSymbolsTrigger);
        }
        // Static offers stay in their blocks; old host-bound macro offers are
        // replaced as a whole. The live recipe is never mutated on failure.
        let mut blocks = recipe.blocks.clone();
        blocks.retain(|b| {
            !matches!(b, Block::Tools(v) if v.iter().any(|o| matches!(o, Offer::SymbolMacro { .. })))
        });
        if !offers.is_empty() {
            blocks.push(Block::Tools(offers.to_vec()));
        }
        let mut proposed = recipe.as_ref().clone();
        proposed.blocks = blocks;
        if proposed.offers_fit() {
            return Ok(proposed.blocks);
        }
        for block in &recipe.blocks {
            if let Block::Tools(static_offers) = block {
                for offer in static_offers {
                    if matches!(offer, Offer::SymbolMacro { .. }) {
                        continue;
                    }
                    if let Offer::Symbol { code, .. } = offer
                        && codes.contains(code)
                    {
                        return Err(BindError::DuplicateSymbol(*code));
                    }
                }
            }
        }
        Err(BindError::Offers)
    }
    /// Whether a proposed macro-symbol table can be installed on this Trigger.
    /// Used before publishing a binding so a conflict never leaves a broken
    /// recipe behind.
    pub fn validate_symbol_macro_offers(
        &self,
        h: Handle,
        offers: &[Offer],
    ) -> Result<(), BindError> {
        self.proposed_symbol_macro_blocks(h, offers).map(|_| ())
    }
    /// Synchronize the macro-symbol blocks of a newly starting turn with the
    /// Trigger's current recipe. Other blocks stay as the turn snapshot had
    /// them, and turns already in flight are never touched. Called before
    /// request assembly so a grant revoked without an intervening step is not
    /// advertised in the new request.
    pub(crate) fn refresh_turn_symbol_macro_offers(&self, turn: &mut Turn) {
        let Some(current) = self.lookup(turn.source()).and_then(|slot| slot.recipe.clone()) else {
            return;
        };
        let fresh: Vec<Vec<Offer>> = current
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Tools(offers)
                    if offers
                        .iter()
                        .any(|offer| matches!(offer, Offer::SymbolMacro { .. })) =>
                {
                    Some(offers.clone())
                }
                _ => None,
            })
            .collect();
        let Some(recipe) = turn.recipe.as_mut() else {
            return;
        };
        if symbol_macro_blocks_match(&recipe.blocks, &fresh) {
            return;
        }
        let recipe = Arc::make_mut(recipe);
        recipe.blocks.retain(|block| {
            !matches!(block, Block::Tools(offers) if offers.iter().any(|offer| matches!(offer, Offer::SymbolMacro { .. })))
        });
        for offers in fresh {
            recipe.blocks.push(Block::Tools(offers));
        }
    }
    /// Copy the current core-tool allow list of the Trigger's bound recipe
    /// into a turn that has not started yet (a freshly dispatched round or a
    /// round retried after archive deferral). A turn already in flight keeps
    /// the recipe snapshot it was dispatched with: this is only called before
    /// its request is assembled.
    pub(crate) fn refresh_turn_core_allowed(&self, turn: &mut Turn) {
        let Some(current) = self.lookup(turn.source()).and_then(|slot| slot.recipe.as_ref()) else {
            return;
        };
        let allowed = current.core_allowed.clone();
        let Some(recipe) = turn.recipe.as_mut() else {
            return;
        };
        if recipe.core_allowed == allowed {
            return;
        }
        Arc::make_mut(recipe).core_allowed = allowed;
    }
    /// Copy the current caller-visible algorithm names into a turn that has
    /// not yet assembled its model request. In-flight rounds keep their own
    /// recipe snapshot; later rounds (and retries before any stream opened)
    /// see the live enabled registry.
    pub(crate) fn refresh_turn_track_algorithms(&self, turn: &mut Turn, names: Option<Arc<Vec<String>>>) {
        let Some(recipe) = turn.recipe.as_mut() else { return; };
        if recipe.track_algorithms == names {
            return;
        }
        Arc::make_mut(recipe).track_algorithms = names;
    }
    /// Refresh the host-bound macro symbol offers of one Symbols Trigger.
    /// In-flight turns keep the recipe snapshot they were dispatched with.
    pub fn set_symbol_macro_offers(&mut self, h: Handle, offers: Vec<Offer>) -> bool {
        if self.slots.get(h.slot).filter(|s| s.generation == h.generation)
            .and_then(|s| s.recipe.as_ref())
            .is_some_and(|recipe| {
                recipe.protocol() == Protocol::Symbols
                    && symbol_macro_tail_matches(&recipe.blocks, &offers)
            })
        {
            return true;
        }
        let Ok(blocks) = self.proposed_symbol_macro_blocks(h, &offers) else {
            return false;
        };
        let Some(recipe) = self.slots[h.slot].recipe.as_mut() else {
            return false;
        };
        let recipe = Arc::make_mut(recipe);
        recipe.blocks = blocks;
        true
    }
    /// Update the core-tool allow list of a live Trigger's bound recipe. The
    /// prefix catalog itself stays immutable; only which of its tools this
    /// Trigger is offered now changes (for example a `macro` tool appears once
    /// a use grant exists). A turn already dispatched carries its own recipe
    /// snapshot and is not affected.
    pub(crate) fn set_core_allowed(
        &mut self,
        h: Handle,
        allowed: Arc<BTreeSet<String>>,
    ) -> bool {
        let Some(recipe) = self
            .slots
            .get_mut(h.slot)
            .filter(|s| s.generation == h.generation)
            .and_then(|s| s.recipe.as_mut())
        else {
            return false;
        };
        if recipe.core_allowed.as_deref() == Some(&*allowed) {
            return true;
        }
        Arc::make_mut(recipe).core_allowed = Some(allowed);
        true
    }
    /// The suffix a configuration binds: one block per enabled input block, a
    /// frame feed per capture feed that no enabled image/video block names, then
    /// the tail tools. An enabled image/video block is bound to the capture feed
    /// its `feed:<id>` source names (capture key); a positional block feed keeps
    /// the position of its block.
    pub(crate) fn blocks_of(&self, config: &crate::contract::TriggerConfig) -> Vec<Block> {
        use crate::contract::config::BlockKind;
        let capture_of = |spec: &crate::contract::config::BlockSpec| {
            if !matches!(spec.kind, BlockKind::Image | BlockKind::Video) {
                return None;
            }
            let id = spec.source.as_deref()?.strip_prefix("feed:")?.parse::<u32>().ok()?;
            config.capture.feeds.iter().find(|feed| feed.id == id)
        };
        let mut referenced = std::collections::BTreeSet::new();
        for spec in &config.input.blocks {
            if spec.enabled && let Some(feed) = capture_of(spec) {
                referenced.insert(feed.id);
            }
        }
        let mut blocks = Vec::new();
        for (position, spec) in config.input.blocks.iter().enumerate() {
            if !spec.enabled {
                continue;
            }
            let id = position as u32;
            let pre_roll_us = spec.preroll_ms.saturating_mul(1000);
            blocks.push(match spec.kind {
                BlockKind::Text => Block::Text(spec.text.clone()),
                BlockKind::Timing => Block::Timing,
                BlockKind::Tools => Block::Tools(self.offers_named(&spec.params)),
                BlockKind::Image | BlockKind::Video => match capture_of(spec) {
                    // The capture feed is sampled once and installed under its
                    // capture key. The block keeps its configured position; the
                    // feed is not appended a second time below. The pre-roll
                    // lead keeps the earliest start of the old block feed and
                    // capture feed; the capture window itself stays FeedSpec.window.
                    Some(capture) => Block::Feed(Feed {
                        id: capture.id | CAPTURE_FEED_ID_OFFSET,
                        kind: Kind::Frames,
                        pre_roll_us: pre_roll_us.max(
                            capture.window.preroll_ms.unwrap_or(0).saturating_mul(1000),
                        ),
                    }),
                    None => Block::Feed(Feed {
                        id,
                        kind: Kind::Frames,
                        pre_roll_us,
                    }),
                },
                BlockKind::Audio => Block::Feed(Feed {
                    id,
                    kind: Kind::Audio,
                    pre_roll_us,
                }),
                BlockKind::Program | BlockKind::Receipts | BlockKind::Sql => Block::Feed(Feed {
                    id: if spec.source.as_deref() == Some("signal") {
                        id | SIGNAL_FEED_ID_OFFSET
                    } else {
                        id
                    },
                    kind: Kind::Text,
                    pre_roll_us,
                }),
            });
        }
        for feed in &config.capture.feeds {
            if referenced.contains(&feed.id) {
                continue;
            }
            blocks.push(Block::Feed(Feed {
                id: feed.id | CAPTURE_FEED_ID_OFFSET,
                kind: Kind::Frames,
                pre_roll_us: feed.window.preroll_ms.unwrap_or(0).saturating_mul(1000),
            }));
        }
        let tail: Vec<Offer> = config
            .input
            .tools
            .tail
            .iter()
            .filter_map(|name| self.catalog.iter().find(|(n, _)| n == name))
            .map(|(_, offer)| offer.clone())
            .collect();
        if !tail.is_empty() {
            blocks.push(Block::Tools(tail));
        }
        blocks
    }
    /// The catalog offers a `tools` block names in its `names` parameter.
    /// The catalog offers a configuration selects for a Symbols Trigger, in
    /// declaration order. Unknown names, duplicate characters and non-symbol
    /// offers are rejected before any request is assembled. An empty set is
    /// accepted only when the configuration declares `output.macros`: that is
    /// the pure-macro trial shape, whose binds arrive from Ring 1 publications.
    pub(crate) fn symbol_offers_for(
        &self,
        config: &crate::contract::TriggerConfig,
    ) -> Result<Vec<(String, Offer)>, BindError> {
        use crate::contract::config::{BlockKind, Protocol as ConfigProtocol};
        if !matches!(config.inference.protocol, ConfigProtocol::Symbols) {
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        for spec in &config.input.blocks {
            if !spec.enabled || spec.kind != BlockKind::Tools {
                continue;
            }
            if let Some(list) = spec.params.get("names").and_then(Value::as_array) {
                for name in list {
                    if let Some(name) = name.as_str() {
                        names.push(name.to_owned());
                    }
                }
            }
        }
        names.extend(config.input.tools.tail.iter().cloned());
        let mut offers = Vec::new();
        let mut codes: Vec<char> = Vec::new();
        for name in names {
            let Some((_, offer)) = self.catalog.iter().find(|(known, _)| known == &name) else {
                return Err(BindError::UnknownTool(name));
            };
            let code = match offer {
                Offer::Symbol { code, .. } | Offer::SymbolMacro { code, .. } => *code,
                _ => return Err(BindError::UnsupportedSymbol(name)),
            };
            if codes.contains(&code) {
                return Err(BindError::DuplicateSymbol(code));
            }
            codes.push(code);
            offers.push((name, offer.clone()));
        }
        // A pure-macro trial Trigger declares no static action symbol: its
        // only binds are the characters Ring 1 attaches to published macros.
        // The declared `output.macros` allowlist is the explicit opt-in, so a
        // plain Symbols Trigger with no symbol at all keeps its old refusal.
        if offers.is_empty() && config.output.macros.is_empty() {
            return Err(BindError::NoSymbols);
        }
        Ok(offers)
    }
    fn offers_named(&self, params: &serde_json::Map<String, Value>) -> Vec<Offer> {
        params
            .get("names")
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|name| self.catalog.iter().find(|(n, _)| n == name))
                    .map(|(_, offer)| offer.clone())
                    .collect()
            })
            .unwrap_or_default()
    }
    /// Re-derive everything a configuration binds on a contract slot: the
    /// inference profile, the freshness policy, the guard entries and, when a
    /// prompt is already bound, its suffix. In-flight rounds keep the recipe
    /// they were emitted with.
    pub(crate) fn rebind(&mut self, index: usize) {
        use crate::contract::config::{Effort, GuardSpec, Protocol as ConfigProtocol};
        let Some(config) = self.slots[index].config.clone() else {
            return;
        };
        let blocks = self.blocks_of(&config);
        let offered_actions = menu_actions(&blocks, &config.output.actions);
        let s = &mut self.slots[index];
        s.inference = crate::inference::Profile {
            effort: match config.inference.effort {
                Effort::None => crate::inference::Effort::None,
                Effort::Low => crate::inference::Effort::Low,
                Effort::Medium => crate::inference::Effort::Medium,
                Effort::High => crate::inference::Effort::High,
                Effort::Xhigh => crate::inference::Effort::Xhigh,
                Effort::Max => crate::inference::Effort::Max,
            },
            protocol: match config.inference.protocol {
                ConfigProtocol::Functions => Protocol::Functions,
                ConfigProtocol::Compact => Protocol::Compact,
                ConfigProtocol::Symbols => Protocol::Symbols,
            },
            target_ms: config
                .inference
                .target_ttfa_ms
                .and_then(std::num::NonZeroU32::new),
        };
        s.freshness = crate::tools::Freshness {
            max_age_us: config
                .validity
                .max_age_ms
                .and_then(|ms| std::num::NonZeroU64::new(ms.saturating_mul(1000))),
            skip_after_newer_success: config.validity.skip_after_newer_success,
        };
        let mut specs: Vec<(Builtin, GuardSpec)> = Vec::new();
        for guard in &config.validity.guards {
            for method in Builtin::ALL {
                if guard.entry == "*" || guard.entry == method.name() {
                    specs.push((*method, guard.clone()));
                }
            }
        }
        s.guard_specs = specs;
        // `inference.tool_search` is hot: the policy of a recipe that already
        // exists follows the new configuration on the next round. A turn in
        // flight keeps the recipe snapshot it was emitted with.
        // The pure-macro trial stays a Symbols recipe even if a later set
        // edits inference.protocol: no function tool or tool-search parser
        // may come back through the configuration.
        if s.recipe.as_ref().is_some_and(|recipe| recipe.macro_only) {
            // A locked selector recipe (Functions + the single run tool) keeps
            // its protocol; a pure-macro Symbols recipe can never be switched
            // to function tools or a management parser by an editable set.
            s.inference.protocol = if s.recipe.as_ref().is_some_and(|recipe| recipe.protocol() == Protocol::Functions) {
                Protocol::Functions
            } else {
                Protocol::Symbols
            };
        }
        let search_enabled = config.inference.tool_search == crate::contract::config::ToolSearch::On
            && s.inference.protocol == Protocol::Functions;
        if let Some(recipe) = &mut s.recipe {
            let recipe = Arc::make_mut(recipe);
            if recipe.macro_only {
                // A later set must not smuggle static symbols, tail tools or a
                // core catalog back into the pure-macro tier. Host-bound macro
                // characters are refreshed from the live bindings before the
                // next round; nothing else can be offered.
                recipe.blocks = blocks
                    .into_iter()
                    .filter(|block| !matches!(block, Block::Tools(_)))
                    .collect();
                recipe.core_tools = false;
                recipe.menu_actions.clear();
                recipe.search_enabled = false;
                recipe.advanced_tg = false;
                recipe.tg_grammar = TgGrammar::RenewOnly;
                recipe.tg_base = TgGrammar::RenewOnly;
            } else {
                recipe.blocks = blocks;
                recipe.core_tools = config.input.tools.core;
                recipe.menu_actions = offered_actions;
                recipe.search_enabled = search_enabled;
            }
            // A prefix parked for this anchor takes effect with the
            // configuration it was resolved for, and with no other one.
            if let Some((text, point, node)) = recipe.pending_anchor.take()
                && text == config.context.anchor
            {
                recipe.point = point;
                recipe.anchor_node = Some(node);
            }
        }
    }
    /// Trusted host only. Park the prefix a replacement retargets to, or
    /// clear one with `None`. The prefix takes effect when the configuration
    /// that carries `text` becomes effective, so a replacement parked while
    /// rounds are in flight leaves those rounds on their old prefix. Returns
    /// `false` for an instance without a bound prompt.
    pub(crate) fn set_pending_anchor(
        &mut self,
        h: Handle,
        anchor: Option<(String, Arc<CachePoint>, i64)>,
    ) -> bool {
        let Some(recipe) = self
            .slots
            .get_mut(h.slot)
            .filter(|s| s.generation == h.generation)
            .and_then(|s| s.recipe.as_mut())
        else {
            return false;
        };
        Arc::make_mut(recipe).pending_anchor = anchor;
        true
    }
    /// Trusted host only. Record the history node the bound prefix was taken
    /// from, or clear it with `None`. Returns `false` for an instance without
    /// a bound prompt.
    pub(crate) fn set_recipe_anchor_node(&mut self, h: Handle, node: Option<i64>) -> bool {
        let Some(recipe) = self
            .slots
            .get_mut(h.slot)
            .filter(|s| s.generation == h.generation)
            .and_then(|s| s.recipe.as_mut())
        else {
            return false;
        };
        Arc::make_mut(recipe).anchor_node = node;
        true
    }
    /// The final checks a configuration binds to action entries, in declaration
    /// order (a wildcard expands to every method). The callbacks themselves
    /// are host code: the formal host installs the complete per-method list
    /// with [`Kernel::install_declared_guards`]; a legacy
    /// [`Kernel::set_guard`] callback cannot override these declarations.
    pub fn guard_bindings(&self, h: Handle) -> &[(Builtin, crate::contract::config::GuardSpec)] {
        self.lookup(h).map_or(&[], |s| &s.guard_specs)
    }
    /// Resolve and prepare these feeds before a timer fires. No capture here.
    pub fn feeds(&self, h: Handle) -> Option<impl Iterator<Item = Feed> + '_> {
        Some(
            self.lookup(h)?
                .recipe
                .as_ref()?
                .blocks
                .iter()
                .filter_map(|b| match b {
                    Block::Feed(f) => Some(*f),
                    _ => None,
                }),
        )
    }
    /// Timed feeds start ahead of the next deadline. Event triggers instead
    /// resolve their look-back window against the host's retained observations.
    pub fn pre_roll(&self, h: Handle) -> Option<impl Iterator<Item = (u64, Feed)> + '_> {
        let due = self.next_due_us(h)?;
        let can_view = self.permits(h, Rights::VIEW);
        Some(
            self.feeds(h)?
                .filter(move |f| f.pre_roll_us > 0 && (f.kind != Kind::Frames || can_view))
                .map(move |f| (due.saturating_sub(f.pre_roll_us), f)),
        )
    }
    /// Replace one text slot only. Neither tool offers nor history are editable.
    pub fn edit_text(
        &mut self,
        caller: Option<&Turn>,
        h: Handle,
        index: usize,
        text: String,
        allow: impl FnOnce(Option<Handle>, Handle, usize) -> bool,
    ) -> bool {
        if caller
            .is_some_and(|t| !self.may_manage(t, h) || !self.permits(t.source(), Rights::MESSAGE))
            || self.lookup(h).is_none()
            || !allow(caller.map(Turn::source), h, index)
        {
            return false;
        }
        let Some(recipe) = self.slots[h.slot].recipe.as_mut() else {
            return false;
        };
        let Some(Block::Text(old)) = Arc::make_mut(recipe).blocks.get_mut(index) else {
            return false;
        };
        *old = text;
        true
    }
    /// The resolver supplies already prepared data, never wait on I/O here.
    /// Audio blocks stay refused unless the caller uses
    /// [`responses_request_with`] and declares the route capable.
    pub fn responses_request(
        &self,
        t: &Turn,
        now: u64,
        timing: Timing,
        resolve: impl FnMut(Feed) -> Option<Sample>,
    ) -> Result<Value, BuildError> {
        self.responses_request_with(t, now, timing, "", false, resolve)
    }

    /// Build a request with the Timing block's statistical scope and an
    /// explicit audio capability. The resolver returns [`Sample::Missing`]
    /// with an explanatory note for a block the host could not prepare; the
    /// note is rendered in place so every other block keeps its position,
    /// meaning and authorization.
    pub fn responses_request_with(
        &self,
        t: &Turn,
        now: u64,
        timing: Timing,
        scope: &str,
        allow_audio: bool,
        resolve: impl FnMut(Feed) -> Option<Sample>,
    ) -> Result<Value, BuildError> {
        self.responses_request_with_signal_guard(t, now, timing, scope, allow_audio, &HashSet::new(), resolve)
    }

    /// Round118 host-only variant: `stale_signal_feeds` are signal-feed ids whose
    /// payload has no acceptable max_age under the host clock. Their payload is
    /// replaced by an explicit missing note and is never put in a request. Other
    /// feeds and static program/SQL definitions are unchanged.
    pub(crate) fn responses_request_with_signal_guard(
        &self,
        t: &Turn,
        now: u64,
        timing: Timing,
        scope: &str,
        allow_audio: bool,
        stale_signal_feeds: &HashSet<u32>,
        mut resolve: impl FnMut(Feed) -> Option<Sample>,
    ) -> Result<Value, BuildError> {
        if !self.can_execute(t) {
            return Err(BuildError::Denied);
        }
        let slot = self.lookup(t.source()).ok_or(BuildError::Denied)?;
        let recipe = t.recipe.as_ref().ok_or(BuildError::MissingInput)?;
        let mut content = Vec::new();
        let text = |s: &str| json!({"type":"input_text","text":s});
        for block in &recipe.blocks {
            match block {
                Block::Text(s) => {
                    if !s.is_empty() {
                        content.push(text(s))
                    }
                }
                Block::Feed(f) => {
                    if f.id & SIGNAL_FEED_ID_OFFSET != 0 && f.id & CAPTURE_FEED_ID_OFFSET == 0 {
                        // The payload of the signal that woke this round: a
                        // string as it is, any other JSON compact, no payload
                        // as empty text. The host resolves nothing here.
                        let payload = match t.signal_payload() {
                            Some(Value::String(text)) => text.clone(),
                            Some(other) => serde_json::to_string(other).unwrap_or_default(),
                            None => String::new(),
                        };
                        if !payload.is_empty() {
                            if stale_signal_feeds.contains(&f.id) {
                                content.push(text(&format!(
                                    "[host] feed {}: signal payload omitted (round delivery time is from the future or older than max_age_ms)",
                                    f.id & !SIGNAL_FEED_ID_OFFSET
                                )));
                            } else {
                                content.push(text(&payload));
                            }
                        }
                        continue;
                    }
                    match f.kind {
                        Kind::Audio => {
                            if !allow_audio {
                                return Err(BuildError::UnsupportedAudio);
                            }
                            match resolve(*f).ok_or(BuildError::MissingInput)? {
                                Sample::Audio(clips) if !clips.is_empty() => {
                                    for url in clips {
                                        content.push(audio_part(url));
                                    }
                                }
                                Sample::Missing(note) => content.push(text(&note)),
                                _ => return Err(BuildError::MissingInput),
                            }
                        }
                        Kind::Frames => {
                            if !slot.rights.contains(Rights::VIEW) {
                                return Err(BuildError::Denied);
                            }
                            match resolve(*f).ok_or(BuildError::MissingInput)? {
                                Sample::Images(images) if !images.is_empty() => {
                                    for url in images {
                                        content.push(image_part(url));
                                    }
                                }
                                Sample::Video(images) if !images.is_empty() => {
                                    // A capture feed is internally bound with the
                                    // capture bit; the announcement names the
                                    // configuration-visible feed id.
                                    content.push(text(&format!(
                                        "[host] video block {}: {} pre-rolled frame(s)",
                                        f.id & !CAPTURE_FEED_ID_OFFSET,
                                        images.len()
                                    )));
                                    for url in images {
                                        content.push(image_part(url));
                                    }
                                }
                                Sample::Missing(note) => content.push(text(&note)),
                                _ => return Err(BuildError::MissingInput),
                            }
                        }
                        Kind::Text => match resolve(*f).ok_or(BuildError::MissingInput)? {
                            Sample::Text(sample) => {
                                if !sample.is_empty() {
                                    content.push(text(&sample));
                                }
                            }
                            Sample::Missing(note) => content.push(text(&note)),
                            _ => return Err(BuildError::WrongKind),
                        },
                    }
                }
                Block::Timing => {
                    let (schedule, expiry, remaining) = self.timing_schedule(t, slot);
                    let forecast = schedule.forecast(now, expiry, remaining, timing);
                    let mut fields = Vec::new();
                    for (key, sample, n) in [
                        ("TTFT", timing.ttft, forecast.before_first),
                        ("TTFA", timing.ttfa, forecast.before_action),
                        ("response", timing.response, forecast.before_done),
                    ] {
                        if let Some(s) = sample {
                            let mut field = format!(
                                "{key}={}/{}ms",
                                s.p50_us.div_ceil(1000),
                                s.p95_us.div_ceil(1000)
                            );
                            if let Some((a, b)) = n {
                                field.push_str(&format!(" ~{a}/{b} slots"));
                            }
                            fields.push(field);
                        }
                    }
                    let schedule_note = if matches!(schedule, Schedule::Event) {
                        " no fixed schedule"
                    } else {
                        ""
                    };
                    let scope_note = if scope.is_empty() {
                        String::new()
                    } else {
                        format!(" scope=[{scope}]")
                    };
                    let mut line = if fields.is_empty() {
                        format!("p50/p95 no samples{schedule_note}{scope_note}")
                    } else {
                        format!(
                            "p50/p95 {}{schedule_note}{scope_note}",
                            fields.join(" ")
                        )
                    };
                    // The target belongs to this turn, not to the route's
                    // shared statistics or a subsequent hot edit.
                    let profile = t.profile();
                    if let Some(target) = profile.target_ms {
                        line.push_str(&format!(" target_ttfa={target}ms"));
                        if let Some(overrun) = profile.p95_overrun_us(timing) {
                            line.push_str(&format!(" p95_overrun={}ms", overrun.div_ceil(1000)));
                        }
                    }
                    content.push(text(&line));
                }
                Block::Tools(offers) => {
                    let mut menu = Vec::new();
                    // A static HoldKey always decodes as hold_key. Only the
                    // Functions entry can be called by its key_down alias.
                    let key_down_only = t.config().is_some_and(|config| {
                        let names = &config.output.actions;
                        names.iter().any(|n| n == "key_down")
                            && !names.iter().any(|n| n == "hold_key")
                    });
                    for offer in offers {
                        if recipe.macro_only && !matches!(offer, Offer::SymbolMacro { .. }) {
                            continue;
                        }
                        let allowed = match offer {
                            Offer::Symbol { action, .. } => {
                                let entry = action.builtin();
                                !(key_down_only && entry == Builtin::HoldKey)
                                    && action_allowed(slot, t, entry)
                            }
                            Offer::Direct(m) | Offer::Macro { method: m, .. } => {
                                action_allowed(slot, t, *m)
                            }
                            Offer::SymbolMacro { rights, .. } => slot.rights.contains(*rights),
                        };
                        if !allowed {
                            continue;
                        }
                        menu.push(match offer {
                            Offer::Symbol { code, label, .. } => format!("{code}={label}"),
                            Offer::SymbolMacro { code, label, .. } => format!("{code}={label}"),
                            Offer::Macro { id, label, .. } => format!("A {id}={label}"),
                            Offer::Direct(Builtin::Click)
                                if recipe.protocol() == Protocol::Compact =>
                            {
                                "C".into()
                            }
                            Offer::Direct(Builtin::Speak)
                                if recipe.protocol() == Protocol::Compact =>
                            {
                                "S".into()
                            }
                            Offer::Direct(Builtin::HoldKey) if key_down_only => "key_down".into(),
                            Offer::Direct(m) => m.name().to_owned(),
                        });
                    }
                    content.push(text(&format!("Actions: [{}]", menu.join(", "))));
                }
            }
        }
        let mut input: Vec<_> = recipe.point.items().cloned().collect();
        if !content.is_empty() {
            input.push(user_message(content));
        }
        if input.is_empty() {
            return Err(BuildError::MissingInput);
        }
        // Only filter the outgoing tool catalog. History is opaque to ring policy.
        if t.executor_only() {
            let names: Vec<_> = recipe.routes.iter().map(|(name, _)| name).collect();
            let tool = json!({"type":"function","name":"run","description":"Choose at most one listed operation.","parameters":{"type":"object","properties":{"op":{"type":"string","enum":names}},"required":["op"],"additionalProperties":false}});
            return Ok(t.profile().request(Value::Array(input), vec![tool]));
        }
        let deferred = t.config().filter(|_| recipe.search_enabled)
            .map(|config| &config.input.tools.tail);
        let mut tools = recipe.request_tools_where(recipe.search_enabled, |_, entry| {
            entry.is_none_or(|entry| {
                action_allowed(slot, t, entry)
                    && !deferred.is_some_and(|tail| tail.iter().any(|n| n == entry.name()))
            })
        });
        if deferred.is_some() && recipe.core_tools && !recipe.macro_only
            && !tools.iter().any(|tool| tool["type"] == "tool_search")
        {
            tools.push(json!({
                "type":"tool_search", "execution":"client",
                "description":"Load action schemas by exact names from Actions, separated by spaces.",
                "parameters":{"type":"object","properties":{"query":{"type":"string"}},
                              "required":["query"],"additionalProperties":false}
            }));
        }
        // The output allowlist travels with the turn. Rights and remaining
        // fires are live. Automatic renewal needs no token on normal rounds.
        let hint = t.profile().protocol != Protocol::Functions
            && slot.rights.contains(Rights::RENEW)
            && !crate::triggers::exhausted(slot)
            && !slot.schedule.is_some_and(|s| s.remaining == 0)
            && t.config().is_none_or(|c| {
                use crate::contract::config::RenewMode;
                let useful = match c.lifecycle.renew_mode {
                    RenewMode::Explicit => true,
                    RenewMode::Auto => t.is_grace(),
                    RenewMode::Once => false,
                };
                useful && c.output.permits_lifecycle("renew")
            });
        Ok(t.profile().request_with_renewal(Value::Array(input), tools, hint))
    }

    /// The schedule state of the current Trigger version as the forecast
    /// needs it: next timer slot, expiry and remaining future fires. A
    /// condition, signal or external source has no known clock.
    fn timing_schedule(&self, t: &Turn, slot: &crate::Slot) -> (Schedule, u64, u64) {
        if let Some(config) = t.config() {
            let expiry = config.limits.expires_at_us.unwrap_or(u64::MAX);
            match config.source.kind {
                crate::contract::config::SourceKind::Periodic => {
                    let interval = config
                        .source
                        .period_ms
                        .unwrap_or(1)
                        .saturating_mul(1000)
                        .max(1);
                    let due = crate::triggers::due_of(t.source().slot(), slot, config);
                    let interval_us =
                        std::num::NonZeroU64::new(interval).expect("a positive period");
                    let remaining = config
                        .limits
                        .max_fires
                        .map_or(u64::MAX, |n| u64::from(n).saturating_sub(slot.fires));
                    return (
                        Schedule::Periodic {
                            next_us: due,
                            interval_us,
                        },
                        expiry,
                        remaining,
                    );
                }
                crate::contract::config::SourceKind::Once => {
                    let due = crate::triggers::due_of(t.source().slot(), slot, config);
                    // The one shot was consumed when this round started.
                    return (Schedule::Once { due_us: due }, expiry, 0);
                }
                _ => return (Schedule::Event, expiry, 0),
            }
        }
        match slot.schedule {
            Some(p) if let Source::Periodic { period_us, .. } = p.config.source => (
                Schedule::Periodic {
                    next_us: p.due,
                    interval_us: period_us,
                },
                p.config.expires_us,
                u64::from(p.remaining),
            ),
            Some(p) if let Source::Once { .. } = p.config.source => (
                Schedule::Once { due_us: p.due },
                p.config.expires_us,
                u64::from(p.remaining),
            ),
            _ => (Schedule::Event, 0, 0),
        }
    }
}

/// The kernel bits an offer needs to appear in a round's menu.
pub fn offer_rights(offer: &Offer) -> Rights {
    match offer {
        Offer::Symbol { action, .. } => action.builtin().rights(),
        Offer::Direct(m) | Offer::Macro { method: m, .. } => m.rights(),
        Offer::SymbolMacro { rights, .. } => *rights,
    }
}

impl Kernel {
    /// Trusted host policy for the optional pure-macro Ring 2 tier. Only a
    /// Ring 2 model recipe can take it; it removes every tool catalog and
    /// non-macro offer from the recipe and makes later rebinds keep that
    /// shape. A Ring 0/1 turn or a recipe-less slot is refused.
    pub fn set_macro_only(&mut self, h: Handle, on: bool) -> bool {
        if self.ring(h) != Some(Ring::Reactor) {
            return false;
        }
        let Some(slot) = self.slots.get_mut(h.slot).filter(|s| s.generation == h.generation) else {
            return false;
        };
        let Some(recipe) = slot.recipe.as_mut() else {
            return false;
        };
        let recipe = Arc::make_mut(recipe);
        recipe.macro_only = on;
        if on {
            recipe.blocks.retain(|block| match block {
                Block::Tools(offers) => offers.iter().all(|offer| matches!(offer, Offer::SymbolMacro { .. })),
                _ => true,
            });
            // Selector routes are host-refreshed from live grants; a freshly
            // locked recipe starts fail-closed with none until refreshed.
            recipe.routes.clear();
            recipe.core_tools = false;
            recipe.menu_actions.clear();
            recipe.search_enabled = false;
            recipe.advanced_tg = false;
            recipe.tg_grammar = TgGrammar::RenewOnly;
            recipe.tg_base = TgGrammar::RenewOnly;
        }
        true
    }
    /// Replace the operation list of a locked Ring 2 selector recipe's single
    /// `run` tool. Only a macro_only recipe whose prefix speaks Functions may
    /// take routes; each op is a version-pinned macro id the host refreshed
    /// from live use grants and the output allowlist. The destination handle
    /// is the selector itself: prompt assembly only reads the names, and the
    /// host executes a chosen op through its macro runner, never `run_macro`.
    pub fn set_macro_selector_ops(&mut self, h: Handle, ops: &[String]) -> bool {
        if self.ring(h) != Some(Ring::Reactor) || ops.len() > 64 {
            return false;
        }
        for (idx, op) in ops.iter().enumerate() {
            if op.is_empty()
                || op.len() > 256
                || op.chars().any(char::is_control)
                || ops[..idx].iter().any(|prev| prev == op)
            {
                return false;
            }
        }
        let Some(slot) = self.slots.get_mut(h.slot).filter(|s| s.generation == h.generation) else {
            return false;
        };
        let Some(recipe) = slot.recipe.as_mut() else {
            return false;
        };
        if !recipe.macro_only || recipe.protocol() != Protocol::Functions {
            return false;
        }
        if recipe.routes.len() == ops.len()
            && recipe
                .routes
                .iter()
                .zip(ops.iter())
                .all(|((cur, dest), op)| cur == op && *dest == h)
        {
            return true;
        }
        let recipe = Arc::make_mut(recipe);
        recipe.routes = ops.iter().map(|op| (op.clone(), h)).collect();
        true
    }
    /// Whether this instance is a locked Ring 2 selector recipe: a pure-macro
    /// policy whose prefix speaks Functions and can only carry the host-built
    /// `run` tool. This is distinct from the Symbols macro_only trial.
    pub fn macro_selector(&self, h: Handle) -> bool {
        self.slots
            .get(h.slot)
            .filter(|slot| slot.generation == h.generation)
            .and_then(|slot| slot.recipe.as_ref())
            .is_some_and(|recipe| recipe.macro_only && recipe.protocol() == Protocol::Functions)
    }
    /// Whether the host's pure-macro Ring 2 policy is active on this instance.
    /// The recipe flag, not the editable contract config, is authoritative:
    /// a later `tg set` cannot clear it, and an empty `output.macros` on a
    /// policy-bound recipe means no macro is allowed (never unrestricted).
    pub fn macro_only(&self, h: Handle) -> bool {
        self.slots
            .get(h.slot)
            .filter(|slot| slot.generation == h.generation)
            .and_then(|slot| slot.recipe.as_ref())
            .is_some_and(|recipe| recipe.macro_only)
    }
    /// Whether the host opened the complete Ring 1 management grammar for this
    /// instance. Derived from the locked recipe, so a contract edit cannot
    /// silently close it again.
    pub fn management_enabled(&self, h: Handle) -> bool {
        self.slots
            .get(h.slot)
            .filter(|slot| slot.generation == h.generation)
            .and_then(|slot| slot.recipe.as_ref())
            .is_some_and(|recipe| recipe.advanced_tg)
    }
    /// Trusted host policy, frozen into each dispatched recipe.
    pub fn enable_management(&mut self, h: Handle, on: bool) -> bool {
        if self.ring(h) != Some(Ring::Supervisor) {
            return false;
        }
        let Some(recipe) = self.slots[h.slot].recipe.as_mut() else {
            return false;
        };
        let recipe = Arc::make_mut(recipe);
        recipe.advanced_tg = on;
        recipe.tg_grammar = if on { TgGrammar::Full } else { recipe.tg_base };
        true
    }
    pub(crate) fn resolve_children(&mut self, t: &Turn, point: Option<&Arc<CachePoint>>) {
        // Ordinary `new self` children need FIRE and COMMIT from the parent.
        // A `sleep` child is the one exception: the sleep command itself just
        // withdrew the parent's FIRE with its own stop fire, so COMMIT (with
        // the parent recorded stopped) is enough to activate that child. A
        // later COMMIT revocation, or a FIRE withdrawal that did not stop the
        // parent, still retires every waiting child. A failed turn passes
        // `point=None` and always retires them.
        let commit_live = self.permits(t.source, Rights::COMMIT);
        let fire_live = self.permits(t.source, Rights::FIRE);
        let sampling_live = self.permits(t.source, Rights::VIEW | Rights::CAPTURE);
        let self_stopped = commit_live && self.slots[t.source.slot].stopped;
        for s in &mut self.slots {
            if s.awaiting != Some((t.source, t.sequence)) {
                continue;
            }
            let sleep_live = s.awaiting_commit_only && self_stopped;
            // A staged watcher can only acquire sampling authority at commit.
            // Its creator may have lost that authority since the command.
            let watcher = s.config.as_ref().is_some_and(|config|
                config.source.kind == crate::contract::config::SourceKind::FrameChange);
            s.awaiting = None;
            s.awaiting_commit_only = false;
            if let Some(p) = point
                && commit_live
                && (fire_live || sleep_live)
                && (!watcher || sampling_live)
                && s.state == crate::State::Running
            {
                if let Some(recipe) = s.recipe.as_mut() {
                    Arc::make_mut(recipe).point = p.clone();
                }
            } else {
                s.retire()
            }
        }
    }
}
/// Capture feeds are bound with this bit set in their id, so that they never
/// collide with the id of a sourced input block, which is its position.
pub const CAPTURE_FEED_ID_OFFSET: u32 = 1 << 31;
/// A block that reads the payload of the signal which woke the round is bound
/// with this bit set in its id, between the positions of the blocks and the
/// capture feeds. `input.blocks` holds at most 32 entries, so the three ranges
/// never meet.
pub const SIGNAL_FEED_ID_OFFSET: u32 = 1 << 30;
/// Reserved configuration id of a round's ephemeral view observation. The
/// recipe binds it with `CAPTURE_FEED_ID_OFFSET` set like any capture feed;
/// configuration validation keeps `capture.feeds[*].id` below this value so
/// the two can never meet.
pub const VIEW_FEED_ID: u32 = 0x7FFF_FFFE;

#[cfg(test)]
mod catalog_tests {
    use super::*;

    #[test]
    fn action_names_and_entry_filters_agree_for_each_alias() {
        for &entry in Builtin::ALL {
            for &name in builtin_core_names(entry) {
                assert!(action_entries(name).contains(&entry), "missing {entry:?} for {name}");
            }
        }
        for tool in crate::host::assembly::core_tools() {
            let Some(name) = tool["name"].as_str() else { continue };
            for &entry in action_entries(name) {
                assert!(builtin_core_names(entry).contains(&name), "missing {name} for {entry:?}");
            }
        }
    }

    #[test]
    fn projected_catalog_preserves_order_duplicates_and_original_grammar() {
        let full = json!({"type":"function","name":"tg","description":"original"});
        let search = json!({"type":"tool_search"});
        let click = json!({"type":"function","name":"click"});
        let hidden = json!({"type":"function","name":"old_handler"});
        let core = vec![
            hidden,
            json!({"type":"function","name":"drag","parameters":{
                "properties":{"x":{"type":"integer"},"y":{"type":"integer"},"id":{"type":"integer"}}
            }}),
            full.clone(),
            search.clone(),
            click.clone(),
            full.clone(),
        ];
        let point = CachePoint::committed(vec![], core.clone(), Protocol::Functions).unwrap();
        let mut recipe = Recipe {
            routes: vec![],
            advanced_tg: false,
            macro_only: false,
            tg_grammar: TgGrammar::RenewOnly,
            tg_base: TgGrammar::RenewOnly,
            point,
            search_enabled: false,
            blocks: vec![],
            core_tools: true,
            core_allowed: Some(Arc::new(BTreeSet::from(["tg".into(), "click".into(), "drag".into()]))),
            track_algorithms: None,
            menu_actions: vec!["drag".into()],
            anchor_node: None,
            pending_anchor: None,
        };
        let reduced = recipe.request_tools(false);
        assert_eq!(reduced.len(), 2);
        assert_eq!(reduced[0], reduced[1]);
        assert_eq!(
            reduced[0]["parameters"]["properties"]["cmd"]["enum"],
            json!(["+"])
        );
        recipe.tg_grammar = TgGrammar::RingDefault;
        let supervisor = crate::harness::schema_for(Exposure::for_ring(
            crate::contract::config::Ring::Supervisor,
        ));
        assert_eq!(
            recipe.request_tools(false),
            [supervisor.clone(), supervisor]
        );
        recipe.menu_actions.push("click".into());
        recipe.tg_grammar = TgGrammar::Full;
        assert_eq!(
            recipe.request_tools(true),
            [full.clone(), search, click, full]
        );
        assert_eq!(*recipe.point.core, core);
        recipe.core_tools = false;
        assert!(recipe.request_tools(true).is_empty());
    }
}

// --- P08 checkpoint helpers: controlled Recipe export/import (no raw chat in host state) ---
fn checkpoint_protocol(p: Protocol) -> &'static str { match p { Protocol::Functions => "functions", Protocol::Compact => "compact", Protocol::Symbols => "symbols" } }
fn checkpoint_tg_grammar(g: TgGrammar) -> &'static str { match g { TgGrammar::Full => "full", TgGrammar::RingDefault => "ring_default", TgGrammar::RenewOnly => "renew_only" } }
fn parse_checkpoint_protocol(s: &str) -> Option<Protocol> { match s { "functions" => Some(Protocol::Functions), "compact" => Some(Protocol::Compact), "symbols" => Some(Protocol::Symbols), _ => None } }
fn parse_checkpoint_tg_grammar(s: &str) -> Option<TgGrammar> { match s { "full" => Some(TgGrammar::Full), "ring_default" => Some(TgGrammar::RingDefault), "renew_only" => Some(TgGrammar::RenewOnly), _ => None } }
impl Recipe {
    pub(crate) fn checkpoint_export(&self, stored: Option<i64>) -> crate::checkpoint::RecipeCheckpoint {
        let anchored = stored.is_some() || self.anchor_node.is_some();
        crate::checkpoint::RecipeCheckpoint {
            anchor_node: self.anchor_node,
            prefix_node: stored.filter(|node| Some(*node) != self.anchor_node),
            rewind_depth: None,
            routes: self.routes.iter().map(|(name, h)| (name.clone(), crate::checkpoint::HandleCheckpoint { kernel: h.kernel, slot: h.slot, generation: h.generation })).collect(),
            advanced_tg: self.advanced_tg,
            macro_only: self.macro_only,
            tg_grammar: checkpoint_tg_grammar(self.tg_grammar).to_owned(),
            tg_base: checkpoint_tg_grammar(self.tg_base).to_owned(),
            search_enabled: self.search_enabled,
            core_tools: self.core_tools,
            core_allowed: self.core_allowed.as_ref().map(|set| set.iter().cloned().collect()),
            menu_actions: self.menu_actions.clone(),
            // A root prefix created by a fresh registration can be rebuilt from
            // its definition-only items/core. A committed conversation is anchored
            // to an archive node and is never written into the checkpoint.
            fresh_items: (!anchored).then(|| self.point.items().cloned().collect()),
            fresh_core: (!anchored).then(|| (*self.point.core).clone()),
            protocol: checkpoint_protocol(self.protocol()).to_owned(),
        }
    }
}
impl Kernel {
    pub(crate) fn restore_recipe_checkpoint(&mut self, h: Handle, point: Arc<CachePoint>, cp: &crate::checkpoint::RecipeCheckpoint) -> Result<(), String> {
        let Some(protocol) = parse_checkpoint_protocol(&cp.protocol) else { return Err("unknown recipe protocol".to_owned()); };
        if point.protocol != protocol { return Err("recipe protocol does not match its prefix".to_owned()); }
        let Some(tg_grammar) = parse_checkpoint_tg_grammar(&cp.tg_grammar) else { return Err("unknown tg grammar".to_owned()); };
        let Some(tg_base) = parse_checkpoint_tg_grammar(&cp.tg_base) else { return Err("unknown tg base grammar".to_owned()); };
        let Some(slot) = self.slots.get_mut(h.slot).filter(|s| s.generation == h.generation) else { return Err("restored recipe has no matching slot".to_owned()); };
        let Some(config) = slot.config.clone() else { return Err("restored recipe has no configuration".to_owned()); };
        let blocks = self.blocks_of(&config);
        let routes: Vec<(String, Handle)> = cp.routes.iter().map(|(name, hc)| (name.clone(), Handle { kernel: hc.kernel, slot: hc.slot, generation: hc.generation })).collect();
        let recipe = Recipe {
            routes, advanced_tg: cp.advanced_tg, macro_only: cp.macro_only, tg_grammar, tg_base, search_enabled: cp.search_enabled,
            point, blocks, core_tools: cp.core_tools,
            core_allowed: cp.core_allowed.as_ref().map(|names| Arc::new(names.iter().cloned().collect::<BTreeSet<String>>())),
            menu_actions: cp.menu_actions.clone(), anchor_node: cp.anchor_node, pending_anchor: None,
            // P04 tracking enum is refreshed from the live registry before every
            // restored turn; it is not part of the persisted definition.
            track_algorithms: None,
        };
        self.slots[h.slot].recipe = Some(Arc::new(recipe));
        Ok(())
    }
}

pub(crate) fn checkpoint_fresh_point(cp: &crate::checkpoint::RecipeCheckpoint) -> Result<Arc<CachePoint>, String> {
    let items = cp.fresh_items.clone().ok_or_else(|| "checkpoint recipe has neither anchor node nor fresh prefix".to_owned())?;
    let core = cp.fresh_core.clone().ok_or_else(|| "checkpoint recipe lacks fresh core catalog".to_owned())?;
    let protocol = parse_checkpoint_protocol(&cp.protocol).ok_or_else(|| "unknown recipe protocol".to_owned())?;
    CachePoint::committed(items, core, protocol).ok_or_else(|| "fresh recipe prefix cannot be rebuilt".to_owned())
}

fn symbol_macro_offer_eq(a: &Offer, b: &Offer) -> bool {
    matches!(
        (a, b),
        (
            Offer::SymbolMacro {
                code: ca,
                id: ia,
                version: va,
                label: la,
                rights: ra,
            },
            Offer::SymbolMacro {
                code: cb,
                id: ib,
                version: vb,
                label: lb,
                rights: rb,
            },
        ) if ca == cb && ia == ib && va == vb && la == lb && ra == rb
    )
}

fn has_symbol_macro(offers: &[Offer]) -> bool {
    offers.iter().any(|offer| matches!(offer, Offer::SymbolMacro { .. }))
}

fn symbol_macro_tail_matches(blocks: &[Block], offers: &[Offer]) -> bool {
    if offers.is_empty() {
        return !blocks.iter().any(|block| match block {
            Block::Tools(existing) => has_symbol_macro(existing),
            _ => false,
        });
    }
    let Some((Block::Tools(last), prefix)) = blocks.split_last() else {
        return false;
    };
    if prefix.iter().any(|block| match block {
        Block::Tools(existing) => has_symbol_macro(existing),
        _ => false,
    }) {
        return false;
    }
    last.len() == offers.len()
        && last
            .iter()
            .zip(offers.iter())
            .all(|(a, b)| symbol_macro_offer_eq(a, b))
}

fn symbol_macro_blocks_match(blocks: &[Block], fresh: &[Vec<Offer>]) -> bool {
    let mut existing = blocks.iter().filter_map(|block| match block {
        Block::Tools(offers) if has_symbol_macro(offers) => Some(offers.as_slice()),
        _ => None,
    });
    for wanted in fresh {
        let Some(cur) = existing.next() else {
            return false;
        };
        if cur.len() != wanted.len()
            || !cur
                .iter()
                .zip(wanted.iter())
                .all(|(a, b)| symbol_macro_offer_eq(a, b))
        {
            return false;
        }
    }
    existing.next().is_none()
}

#[cfg(test)]
impl CachePoint {
    pub(crate) fn for_test_branch(parent: &Arc<CachePoint>, delta: Vec<Arc<Value>>) -> Arc<CachePoint> {
        Arc::new(CachePoint {
            mentions: OnceLock::new(),
            #[cfg(feature = "sqlite")]
            storage: Default::default(),
            #[cfg(feature = "sqlite")]
            provenance: Default::default(),
            #[cfg(feature = "sqlite")]
            origin: parent.origin,
            parent: Some(Arc::clone(parent)),
            delta,
            core: Arc::clone(&parent.core),
            protocol: parent.protocol,
        })
    }
}

#[cfg(test)]
impl Recipe {
    pub(crate) fn for_test(point: Arc<CachePoint>) -> Recipe {
        Recipe {
            routes: vec![],
            advanced_tg: false,
            macro_only: false,
            tg_grammar: TgGrammar::RenewOnly,
            tg_base: TgGrammar::RenewOnly,
            search_enabled: false,
            point,
            blocks: vec![],
            core_tools: true,
            core_allowed: None,
            track_algorithms: None,
            menu_actions: vec![],
            anchor_node: None,
            pending_anchor: None,
        }
    }
}

#[cfg(test)]
mod staged_commit_tests {
    use super::*;
    use crate::{Carried, State, Target, Turn};
    use std::sync::Arc;

    fn test_recipe(point: Arc<CachePoint>) -> Arc<Recipe> {
        Arc::new(Recipe {
            routes: vec![], advanced_tg: false, macro_only: false,
            tg_grammar: TgGrammar::RenewOnly, tg_base: TgGrammar::RenewOnly,
            point, search_enabled: false, blocks: vec![], core_tools: true, core_allowed: None,
            track_algorithms: None, menu_actions: vec![], anchor_node: None, pending_anchor: None,
        })
    }

    fn staged_fixture(sleep: bool) -> (Kernel, Handle, u64, Turn, Arc<CachePoint>, Arc<CachePoint>) {
        let mut k = Kernel::new(4);
        let parent = k.register(0, Rights::ALL).expect("parent slot");
        let child = k.register(1, Rights::ALL).expect("child slot");
        let old = CachePoint::committed(vec![json!({"role":"user","content":"seed"})], vec![], Protocol::Functions).unwrap();
        let parent_recipe = test_recipe(old.clone());
        let child_recipe = test_recipe(old.clone());
        let sequence = 42;
        let turn = Turn {
            fired_us: 0, opportunity_us: 0, evidence_us: None, evidence_deadline_us: None, evidence_generation: None, recipe: Some(Arc::clone(&parent_recipe)), renew_requested: false,
            collected: true, staged: true, macro_sent: false, source: parent,
            ring: Ring::Reactor, sequence, grace: false, target: Target::Llm, depth: 0,
            grant: None, signal: None, cancellation: None,
            carried: Arc::new(Carried { inference: Default::default(), config: None, caller: None }),
        };
        k.slots[parent.slot].active = 1;
        k.slots[parent.slot].recipe = Some(parent_recipe);
        if sleep {
            // `sleep` stopped the parent's FIRE but retains COMMIT; only that
            // combination may activate an awaiting_commit_only child.
            k.slots[parent.slot].stopped = true;
            k.slots[parent.slot].rights.0 &= !Rights::FIRE.0;
        }
        k.slots[child.slot].state = State::Running;
        k.slots[child.slot].awaiting = Some((parent, sequence));
        k.slots[child.slot].awaiting_commit_only = sleep;
        k.slots[child.slot].recipe = Some(child_recipe);
        k.inflight.insert((parent, sequence), 0);
        let handle = k.slots[child.slot].recipe.as_ref().unwrap().point.clone();
        (k, parent, sequence, turn, old, handle)
    }

    #[test]
    fn staged_children_stay_awaiting_until_the_branch_is_accepted_and_retire_on_handoff_failure() {
        for sleep in [false, true] {
            let (mut k, parent, _sequence, mut turn, old, _) = staged_fixture(sleep);
            let child = Handle { kernel: parent.kernel, slot: 1, generation: k.slots[1].generation };
            let point = k.commit_branch_deferred_shared(&mut turn, vec![Arc::new(json!({"role":"assistant","content":"unarchived"}))]).expect("branch point");
            assert!(turn.staged, "staged remains true until host acceptance (sleep={sleep})");
            assert!(!turn.collected, "branch construction consumed the collected suffix (sleep={sleep})");
            let s = &k.slots[child.slot];
            assert!(s.state == State::Running, "child still Running before acceptance (sleep={sleep})");
            assert_eq!(s.awaiting, Some((parent, 42)), "child is still owned by the unaccepted parent turn");
            assert_eq!(s.awaiting_commit_only, sleep);
            assert!(Arc::ptr_eq(&s.recipe.as_ref().unwrap().point, &old), "child must not point at the unarchived new point");
            assert!(!Arc::ptr_eq(&s.recipe.as_ref().unwrap().point, &point));
            // Err-B path: handoff failed, so activate_staged_children is not called;
            // the ordinary failed-turn path retires still-staged children.
            k.fail(turn);
            assert_eq!(k.slots[parent.slot].active, 0, "parent in-flight slot released (sleep={sleep})");
            let s = &k.slots[child.slot];
            assert!(s.state == State::Vacant, "unaccepted child retired (sleep={sleep})");
            assert!(s.awaiting.is_none());
            assert!(!s.rights.contains(Rights::FIRE));
            assert!(Arc::ptr_eq(&s.recipe.as_ref().unwrap().point, &old), "retired child never adopted the unarchived point");
            assert!(!Arc::ptr_eq(&s.recipe.as_ref().unwrap().point, &point));
        }
    }

    #[test]
    fn accepted_branch_activates_new_and_sleep_children_on_the_new_point() {
        for sleep in [false, true] {
            let (mut k, parent, _sequence, mut turn, old, _) = staged_fixture(sleep);
            let child = Handle { kernel: parent.kernel, slot: 1, generation: k.slots[1].generation };
            let point = k.commit_branch_deferred_shared(&mut turn, vec![Arc::new(json!({"role":"assistant","content":"accepted"}))]).expect("branch point");
            k.activate_staged_children(&mut turn, &point);
            assert!(!turn.staged, "accepted commit clears staged (sleep={sleep})");
            let s = &k.slots[child.slot];
            assert!(s.state == State::Running, "eligible child remains Running (sleep={sleep})");
            assert!(s.awaiting.is_none());
            assert!(!s.awaiting_commit_only);
            assert!(s.rights.contains(Rights::FIRE));
            assert!(Arc::ptr_eq(&s.recipe.as_ref().unwrap().point, &point), "child binds only to the accepted point (sleep={sleep})");
            assert!(!Arc::ptr_eq(&s.recipe.as_ref().unwrap().point, &old));
        }
    }

    #[test]
    fn unchanged_menu_and_core_allowed_updates_do_not_clone_shared_recipes() {
        let mut k = Kernel::new(2);
        let h = k.register(0, Rights::ALL).expect("slot");
        let point = CachePoint::committed(vec![json!({"role":"user","content":"seed"})], vec![], Protocol::Functions).unwrap();
        let initial_allowed: Arc<BTreeSet<String>> = Arc::new(["renew".to_owned(), "view".to_owned()].into_iter().collect());
        let recipe = Arc::new(Recipe {
            routes: vec![("macro_a@1".to_owned(), h)],
            advanced_tg: false,
            macro_only: true,
            tg_grammar: TgGrammar::RenewOnly,
            tg_base: TgGrammar::RenewOnly,
            point,
            search_enabled: false,
            blocks: vec![],
            core_tools: true,
            core_allowed: Some(Arc::clone(&initial_allowed)),
            track_algorithms: Some(Arc::new(vec!["yolo".to_owned()])),
            menu_actions: vec![],
            anchor_node: None,
            pending_anchor: None,
        });
        k.slots[h.slot].ring = Ring::Reactor;
        k.slots[h.slot].recipe = Some(Arc::clone(&recipe));

        // Simulate an in-flight turn holding a shared Arc<Recipe> clone.
        let mut inflight_turn = Turn {
            fired_us: 0,
            opportunity_us: 0,
            evidence_us: None,
            evidence_deadline_us: None,
            evidence_generation: None,
            recipe: Some(Arc::clone(&recipe)),
            renew_requested: false,
            collected: false,
            staged: false,
            macro_sent: false,
            source: h,
            ring: Ring::Reactor,
            sequence: 1,
            grace: false,
            target: Target::Llm,
            depth: 0,
            grant: None,
            signal: None,
            cancellation: None,
            carried: Arc::new(Carried { inference: Default::default(), config: None, caller: None }),
        };

        // Equivalent sets/ops/tracks must preserve Arc::ptr_eq without COW cloning.
        let same_allowed = Arc::new(["renew".to_owned(), "view".to_owned()].into_iter().collect());
        assert!(k.set_core_allowed(h, same_allowed));
        assert!(k.set_macro_selector_ops(h, &["macro_a@1".to_owned()]));
        assert!(!k.set_symbol_macro_offers(h, vec![]));
        k.refresh_turn_track_algorithms(&mut inflight_turn, Some(Arc::new(vec!["yolo".to_owned()])));
        let slot_recipe = k.slots[h.slot].recipe.as_ref().unwrap();
        assert!(Arc::ptr_eq(slot_recipe, &recipe));
        assert!(Arc::ptr_eq(slot_recipe.core_allowed.as_ref().unwrap(), &initial_allowed));
        assert!(Arc::ptr_eq(inflight_turn.recipe.as_ref().unwrap(), &recipe));

        // Same invariant for Symbols macro offers on a second slot.
        let sym_h = k.register(1, Rights::ALL).expect("symbols slot");
        let sym_point = CachePoint::committed(vec![json!({"role":"user","content":"seed"})], vec![], Protocol::Symbols).unwrap();
        let offer = Offer::SymbolMacro {
            code: 'a',
            id: "tap".to_owned(),
            version: 1,
            label: "tap".to_owned(),
            rights: Rights::FIRE,
        };
        let sym_recipe = Arc::new(Recipe {
            routes: vec![],
            advanced_tg: false,
            macro_only: false,
            tg_grammar: TgGrammar::RenewOnly,
            tg_base: TgGrammar::RenewOnly,
            point: sym_point,
            search_enabled: false,
            blocks: vec![Block::Tools(vec![offer.clone()])],
            core_tools: true,
            core_allowed: None,
            track_algorithms: None,
            menu_actions: vec![],
            anchor_node: None,
            pending_anchor: None,
        });
        k.slots[sym_h.slot].recipe = Some(Arc::clone(&sym_recipe));
        assert!(k.set_symbol_macro_offers(sym_h, vec![offer]));
        assert!(Arc::ptr_eq(k.slots[sym_h.slot].recipe.as_ref().unwrap(), &sym_recipe));
        assert!(k.set_symbol_macro_offers(sym_h, vec![]));
        assert!(!Arc::ptr_eq(k.slots[sym_h.slot].recipe.as_ref().unwrap(), &sym_recipe));

        // An actual change COW-forks only the slot recipe, keeping the in-flight snapshot isolated.
        let changed_allowed = Arc::new(["renew".to_owned()].into_iter().collect());
        assert!(k.set_core_allowed(h, changed_allowed));
        let updated_recipe = k.slots[h.slot].recipe.as_ref().unwrap();
        assert!(!Arc::ptr_eq(updated_recipe, &recipe));
        assert!(Arc::ptr_eq(inflight_turn.recipe.as_ref().unwrap(), &recipe));
    }
}
