//! Per-model limits and the token heuristics they parameterize.
//!
//! Every function here is pure: it reads its arguments and returns a number.
//! Nothing in this module sends a request or touches a clock.

use super::shape::{Detail, ImageShape};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A quotient that is an integer in exact arithmetic can land a few ULPs
/// above it in binary floating point. The guard keeps `ceil` from rounding
/// such a value up to the next token.
const ROUNDING_GUARD: f64 = 1e-9;

/// Coefficients of the text token heuristic.
///
/// `tokens = ceil(ascii_bytes / ascii_bytes_per_token + wide_chars / wide_chars_per_token)`
///
/// `ascii_bytes` counts UTF-8 bytes of ASCII scalars (one byte each);
/// `wide_chars` counts every other Unicode scalar. The envelope constants
/// are added per request, per item, per content part and per tool.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TextRule {
    /// Average UTF-8 bytes of ASCII text per token.
    pub ascii_bytes_per_token: f64,
    /// Average number of non-ASCII Unicode scalars per token.
    pub wide_chars_per_token: f64,
    /// Framing tokens added once per request.
    pub per_request: u64,
    /// Envelope tokens per Responses item and per injected message.
    pub per_item: u64,
    /// Envelope tokens per content part, text or image.
    pub per_block: u64,
    /// Framing tokens per tool definition, on top of its serialized JSON.
    pub per_tool: u64,
}

impl Default for TextRule {
    /// Conservative starting point, not a measurement. See `docs/BUDGET.md`.
    fn default() -> Self {
        Self {
            ascii_bytes_per_token: 3.5,
            wide_chars_per_token: 1.0,
            per_request: 4,
            per_item: 4,
            per_block: 2,
            per_tool: 2,
        }
    }
}

impl TextRule {
    pub fn is_valid(&self) -> bool {
        self.ascii_bytes_per_token.is_finite()
            && self.ascii_bytes_per_token > 0.0
            && self.wide_chars_per_token.is_finite()
            && self.wide_chars_per_token > 0.0
    }

    /// ASCII bytes and non-ASCII scalars of a string.
    pub fn split(text: &str) -> (u64, u64) {
        if text.is_ascii() {
            return (text.len() as u64, 0);
        }
        text.chars().fold((0, 0), |(ascii, wide), c| {
            if c.is_ascii() {
                (ascii.saturating_add(1), wide)
            } else {
                (ascii, wide.saturating_add(1))
            }
        })
    }

    /// Tokens for a count of ASCII bytes and non-ASCII scalars.
    /// An invalid rule returns `u64::MAX` so a caller cannot mistake it for a
    /// fit. Estimation also treats a total of `u64::MAX` as a saturation
    /// sentinel and rejects it against a max-sized context.
    pub fn tokens(&self, ascii_bytes: u64, wide_chars: u64) -> u64 {
        if !self.is_valid() {
            return u64::MAX;
        }
        let exact = ascii_bytes as f64 / self.ascii_bytes_per_token
            + wide_chars as f64 / self.wide_chars_per_token;
        if !exact.is_finite() {
            return u64::MAX;
        }
        // The cast saturates for absurd inputs instead of wrapping.
        (exact - ROUNDING_GUARD).ceil().max(0.0) as u64
    }

    pub fn text_tokens(&self, text: &str) -> u64 {
        let (ascii, wide) = Self::split(text);
        self.tokens(ascii, wide)
    }

    /// Cost of one message that carries a single text part.
    pub fn message_tokens(&self, text: &str) -> u64 {
        self.per_item
            .saturating_add(self.per_block)
            .saturating_add(self.text_tokens(text))
    }
}

/// How a provider turns image pixels into visual tokens.
///
/// * `low` is fitted into a `low_edge` square.
/// * `high` keeps the original input and is scaled into the
///   `min_area..=max_area` pixel-area window before inference.
/// * tokens are proportional to the effective area and never exceed `cap`.
///
/// `tokens = min(cap, ceil(effective_area * cap / max_area))`
///
/// A rule with `low_edge == 0` or `cap == 0` is invalid and returns
/// `u64::MAX` from `tokens`, so a caller cannot mistake it for a free image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImageRule {
    /// Edge of the square a `low` image is fitted into.
    pub low_edge: u32,
    /// Pixel area a smaller `high` image is upscaled to. Zero means no floor.
    pub min_area: u64,
    /// Pixel area a larger `high` image is scaled down to.
    pub max_area: u64,
    /// Visual tokens one image may cost at most.
    pub cap: u64,
}

impl Default for ImageRule {
    /// DeepSeek figures checked against the official documentation by the
    /// previous session: 512 low, 544²..1300² window, 1024 tokens per image.
    fn default() -> Self {
        Self {
            low_edge: 512,
            min_area: 544 * 544,
            max_area: 1300 * 1300,
            cap: 1024,
        }
    }
}

impl ImageRule {
    pub fn is_valid(&self) -> bool {
        self.low_edge > 0 && self.cap > 0 && self.max_area > 0 && self.min_area <= self.max_area
    }

    /// Pixel area the provider effectively sees. A zero dimension counts as
    /// a zero-area image; `low` ignores the input size altogether.
    pub fn effective_area(&self, width: u32, height: u32, detail: Detail) -> u64 {
        match detail {
            Detail::Low => u64::from(self.low_edge).pow(2),
            Detail::High => u64::from(width)
                .saturating_mul(u64::from(height))
                .max(self.min_area)
                .min(self.max_area),
        }
    }

    pub fn tokens(&self, width: u32, height: u32, detail: Detail) -> u64 {
        if !self.is_valid() {
            return u64::MAX;
        }
        let area = self.effective_area(width, height, detail);
        let scaled = u128::from(area)
            .saturating_mul(u128::from(self.cap))
            .div_ceil(u128::from(self.max_area));
        scaled.min(u128::from(self.cap)) as u64
    }
}

/// Everything the estimator needs to know about one model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelLimits {
    /// Label only; never used to look anything up.
    pub name: String,
    /// Context window: input tokens plus the reserved output.
    pub context: u64,
    /// Largest output the model accepts.
    pub max_output: u64,
    /// Output reserved when a request does not ask for a specific cap.
    pub default_output: u64,
    pub text: TextRule,
    pub image: ImageRule,
}

impl Default for ModelLimits {
    fn default() -> Self {
        Self::deepseek()
    }
}

impl ModelLimits {
    /// DeepSeek flash. Image figures are verified; the context window and the
    /// output cap are not in the thread evidence and are documented as such.
    pub fn deepseek() -> Self {
        Self {
            name: "deepseek-flash".into(),
            context: 1_000_000,
            max_output: 32_000,
            default_output: 2_048,
            text: TextRule::default(),
            image: ImageRule::default(),
        }
    }

    /// minimax-m4. Context and output follow the user's statement; the image
    /// edges come from a supplementary source and the token cap is borrowed.
    pub fn minimax_m4() -> Self {
        Self {
            name: "minimax-m4".into(),
            context: 1_000_000,
            max_output: 256_000,
            default_output: 2_048,
            text: TextRule::default(),
            image: ImageRule {
                low_edge: 504,
                min_area: 0,
                max_area: 1288 * 1288,
                cap: 1024,
            },
        }
    }

    /// Built-in presets by model name as it appears in a request.
    pub fn preset(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "deepseek" | "deepseek-flash" | "deepseek-v4.1-flash" => Some(Self::deepseek()),
            "deepseek-v4.1-flash-eco-1214" => Some(Self {
                name: "deepseek-v4.1-flash-eco-1214".into(),
                max_output: 384_000,
                ..Self::deepseek()
            }),
            "minimax-m4" | "minimax_m4" | "m4" => Some(Self::minimax_m4()),
            _ => None,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.context == 0 {
            return Err("context must be greater than zero".into());
        }
        if self.max_output == 0 {
            return Err("max_output must be greater than zero".into());
        }
        if !self.text.is_valid() {
            return Err("text coefficients must be finite and greater than zero".into());
        }
        if !self.image.is_valid() {
            return Err(
                "image rule needs low_edge > 0, cap > 0, max_area > 0 and min_area <= max_area"
                    .into(),
            );
        }
        Ok(())
    }

    /// Replace unusable coefficients with the defaults and say what was replaced.
    /// Estimation never panics and never silently reports a wrong number.
    pub fn sanitized(&self) -> (Self, Vec<String>) {
        let mut out = self.clone();
        let mut notes = Vec::new();
        if !out.text.is_valid() {
            out.text = TextRule::default();
            notes.push("text coefficients invalid; using defaults".to_owned());
        }
        if !out.image.is_valid() {
            out.image = ImageRule::default();
            notes.push("image rule invalid; using defaults".to_owned());
        }
        if out.context == 0 {
            notes.push("context is zero; nothing can fit".to_owned());
        }
        if out.max_output == 0 {
            notes.push("max_output is zero; reserved output is zero".to_owned());
        }
        (out, notes)
    }

    /// Apply a JSON object on top of this preset. Objects merge field by
    /// field, everything else replaces. Unknown fields are rejected.
    pub fn with_overrides(&self, overrides: &Value) -> Result<Self, serde_json::Error> {
        let mut base = serde_json::to_value(self)?;
        merge(&mut base, overrides);
        serde_json::from_value(base)
    }

    pub fn text_tokens(&self, text: &str) -> u64 {
        self.text.text_tokens(text)
    }

    pub fn image_tokens(&self, image: &ImageShape) -> u64 {
        self.image.tokens(image.width, image.height, image.detail)
    }

    /// Output tokens held back for the response, never above the model cap.
    pub fn reserved_output(&self, requested: Option<u64>) -> u64 {
        requested.unwrap_or(self.default_output).min(self.max_output)
    }
}

fn merge(base: &mut Value, over: &Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                match base.get_mut(key) {
                    Some(slot) => merge(slot, value),
                    None => {
                        base.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base, over) => *base = over.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitized_reports_zero_max_output() {
        let mut model = ModelLimits::deepseek();
        model.max_output = 0;
        assert!(model.validate().is_err());
        let (clean, notes) = model.sanitized();
        assert_eq!(clean.max_output, 0);
        assert_eq!(clean.reserved_output(Some(128)), 0);
        assert!(
            notes.iter().any(|note| note.contains("max_output")),
            "expected max_output note, got {notes:?}"
        );
    }
}
