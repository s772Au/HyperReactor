//! Request body construction and the per-provider differences that decide
//! which fields are sent and which requests are refused.

use super::{ModelRequest, TransportError, dispatch::Input};
use serde::Serialize;
use serde_json::Value;
use std::time::Duration;

/// One model of a provider and the reasoning efforts it accepts. An empty
/// `efforts` list accepts any effort.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRule {
    pub name: String,
    pub efforts: Vec<String>,
}

impl ModelRule {
    pub fn new(name: impl Into<String>, efforts: &[&str]) -> Self {
        Self {
            name: name.into(),
            efforts: efforts.iter().map(|e| (*e).to_owned()).collect(),
        }
    }
}

/// Everything that differs between providers. The two presets mirror the
/// endpoints, headers, tools policy and timeouts of the existing paths
/// (`kernel/src/resident.rs` for the official endpoint, `browser/amr.py`
/// for the OpenDesign gateway).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    /// Name a [`ModelRequest`] must carry to be served by this transport.
    pub name: String,
    /// Full URL of the Responses endpoint.
    pub endpoint: String,
    /// Send `Accept: text/event-stream` explicitly.
    pub accept_event_stream: bool,
    /// Send `tools` and `tool_choice`. Off by default for the AMR preset.
    pub send_tools: bool,
    /// Refuse requests above this `max_output_tokens`, when set.
    pub max_output_tokens: Option<u32>,
    /// Allowed models and efforts. `None` accepts any model.
    pub models: Option<Vec<ModelRule>>,
    /// DNS, TCP and TLS setup budget.
    pub connect_timeout: Duration,
    /// Budget from the sent request to the complete response headers.
    pub response_timeout: Duration,
    /// Budget for the whole response body.
    pub stream_timeout: Duration,
    /// Longest silence between two reads. `None` waits for the next byte
    /// until the stream budget runs out.
    pub idle_timeout: Option<Duration>,
    /// How long an idle connection is kept for reuse.
    pub idle_connection_age: Duration,
}

impl ProviderConfig {
    /// DeepSeek official endpoint, as used by `resident.rs`.
    pub fn deepseek_official() -> Self {
        Self {
            name: "deepseek-official".into(),
            endpoint: "https://api.deepseek.com/responses".into(),
            accept_event_stream: true,
            send_tools: true,
            max_output_tokens: None,
            models: None,
            connect_timeout: Duration::from_secs(8),
            response_timeout: Duration::from_secs(30),
            stream_timeout: Duration::from_secs(30),
            idle_timeout: None,
            idle_connection_age: Duration::from_secs(90),
        }
    }

    /// OpenDesign AMR gateway, as used by `browser/amr.py`.
    ///
    /// The documented `max_output_tokens` ceiling of 32000 is not enforced:
    /// it has no measurement behind it and `amr.py` passes the value through.
    pub fn opendesign_amr() -> Self {
        Self {
            name: "opendesign-amr".into(),
            endpoint: "https://amr-link.open-design.ai/v1/responses".into(),
            accept_event_stream: false,
            send_tools: false,
            max_output_tokens: None,
            models: Some(vec![
                ModelRule::new("minimax-m4", &["low", "medium", "high", "xhigh", "max"]),
                ModelRule::new("deepseek-v4.1-flash", &["none", "low", "high", "max"]),
                ModelRule::new(
                    "deepseek-v4.1-flash-eco-1214",
                    &["none", "low", "medium", "high", "xhigh", "max"],
                ),
            ]),
            connect_timeout: Duration::from_secs(8),
            response_timeout: Duration::from_secs(35),
            stream_timeout: Duration::from_secs(90),
            idle_timeout: None,
            idle_connection_age: Duration::from_secs(90),
        }
    }
}

/// Validates a request against the provider and builds the JSON body.
///
/// The body always carries `model`, `stream` and `input`. `reasoning.effort`,
/// `max_output_tokens`, `tools` and `tool_choice` are added when the request
/// asks for them and the provider allows them.
pub fn build_body(
    provider: &ProviderConfig,
    request: &ModelRequest,
) -> Result<Value, TransportError> {
    serde_json::to_value(checked_body(provider, request)?)
        .map_err(|_| TransportError::Protocol("cannot encode request".into()))
}

// The HTTP path serializes this view directly. Keep the old JSON map's key
// order so that even the bytes on the wire (including the prefix) agree.
#[derive(Serialize)]
pub(super) struct Body<'a> {
    pub(super) input: Input<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<Reasoning<'a>>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a [Value]>,
}

#[derive(Serialize)]
struct Reasoning<'a> {
    effort: &'a str,
}

impl Body<'_> {
    pub(super) fn tools_capacity_hint(&self) -> usize {
        self.tools.map_or(0, |tools| tools.len().saturating_mul(512))
    }

    /// Safe typed encoder for a Body with shared image slots. Top-level member
    /// order mirrors the struct declaration (and therefore serde's ordinary
    /// output exactly): input, instructions, max_output_tokens, model,
    /// reasoning, stream, tool_choice, tools. Every value except the shared
    /// URL strings is written by serde_json itself; the String is freshly
    /// owned by this call. No unchecked UTF-8 conversion exists on this path.
    pub(super) fn encode_shared(&self, capacity: usize) -> Result<String, ()> {
        use std::fmt::Write;
        let mut out = String::with_capacity(capacity);
        let mut scratch = Vec::with_capacity(2048);
        out.push('{');
        out.push_str("\"input\":");
        super::dispatch::append_input_json(&mut out, &mut scratch, &self.input)?;
        if let Some(value) = self.instructions {
            out.push_str(",\"instructions\":");
            super::dispatch::append_json(&mut out, &mut scratch, value)?;
        }
        if let Some(value) = self.max_output_tokens {
            out.push_str(",\"max_output_tokens\":");
            let _ = write!(&mut out, "{value}");
        }
        out.push_str(",\"model\":");
        super::dispatch::append_json(&mut out, &mut scratch, self.model)?;
        if let Some(value) = self.reasoning.as_ref() {
            out.push_str(",\"reasoning\":");
            super::dispatch::append_json(&mut out, &mut scratch, value)?;
        }
        out.push_str(",\"stream\":");
        out.push_str(if self.stream { "true" } else { "false" });
        if let Some(value) = self.tool_choice {
            out.push_str(",\"tool_choice\":");
            super::dispatch::append_json(&mut out, &mut scratch, value)?;
        }
        if let Some(value) = self.tools {
            out.push_str(",\"tools\":");
            super::dispatch::append_json(&mut out, &mut scratch, value)?;
        }
        out.push('}');
        Ok(out)
    }
}

/// A real dispatch must not silently strip an active function menu.
/// Compact and Symbols can still carry an inert catalog with choice "none".
pub(super) fn dispatch_body<'a>(
    provider: &ProviderConfig,
    request: &'a ModelRequest,
) -> Result<Body<'a>, TransportError> {
    let body = checked_body(provider, request)?;
    if !provider.send_tools
        && request.tool_choice.as_deref() != Some("none")
        && (request.tools.as_ref().is_some_and(|tools| !tools.is_empty())
            || request.tool_choice.as_deref() == Some("required"))
    {
        return Err(TransportError::Unsupported(
            "active tool menu would be dropped: use compact/symbols or enable model.send_tools on a compatible endpoint",
        ));
    }
    Ok(body)
}

/// Do not walk input, tools or history during synchronous host preflight.
pub(super) fn checked_body<'a>(
    provider: &ProviderConfig,
    request: &'a ModelRequest,
) -> Result<Body<'a>, TransportError> {
    if request.provider != provider.name {
        return Err(TransportError::UnknownProvider {
            requested: request.provider.clone(),
            available: provider.name.clone(),
        });
    }
    if !request.stream {
        return Err(TransportError::Unsupported("this transport only streams"));
    }
    let rule = match &provider.models {
        Some(models) => Some(
            models
                .iter()
                .find(|rule| rule.name == request.model)
                .ok_or_else(|| TransportError::ModelNotAllowed {
                    model: request.model.clone(),
                    provider: provider.name.clone(),
                })?,
        ),
        None => None,
    };
    if let Some(effort) = &request.effort
        && let Some(rule) = rule
        && !rule.efforts.is_empty()
        && !rule.efforts.contains(effort)
    {
        return Err(TransportError::EffortNotAllowed {
            model: request.model.clone(),
            effort: effort.clone(),
        });
    }
    if let (Some(limit), Some(requested)) = (provider.max_output_tokens, request.max_output)
        && requested > limit
    {
        return Err(TransportError::OutputLimit { requested, limit });
    }
    Ok(Body {
        input: Input { items: &request.input, images: None },
        instructions: request.instructions.as_deref(),
        max_output_tokens: request.max_output,
        model: &request.model,
        reasoning: request.effort.as_deref().map(|effort| Reasoning { effort }),
        stream: true,
        tool_choice: request.tool_choice.as_deref().filter(|_| provider.send_tools),
        tools: request.tools.as_deref().filter(|_| provider.send_tools),
    })
}