use loom_core::{ContentBlock, ErrorKind, ErrorPhase, LoomError, MediaKind, ModelRequest, Usage};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Text,
    Image,
    Audio,
    Video,
    File,
}

impl Modality {
    pub fn name(self) -> &'static str {
        match self {
            Modality::Text => "text",
            Modality::Image => "image",
            Modality::Audio => "audio",
            Modality::Video => "video",
            Modality::File => "file",
        }
    }
}

/// Map a media block kind to the input modality a model must declare to
/// accept it.
pub fn media_kind_to_modality(kind: MediaKind) -> Modality {
    match kind {
        MediaKind::Image => Modality::Image,
        MediaKind::Audio => Modality::Audio,
        MediaKind::Video => Modality::Video,
        MediaKind::File => Modality::File,
    }
}

/// Reject requests containing media whose modality the target model does not
/// declare as an input. Walks nested `ToolResult` content recursively so media
/// produced by tools is gated like user attachments, and never silently drops
/// or downgrades a block.
pub fn validate_request_capabilities(
    request: &ModelRequest,
    capabilities: &ModelCapabilities,
) -> Result<(), LoomError> {
    for message in &request.messages {
        validate_blocks_capabilities(&message.content, capabilities)?;
    }
    Ok(())
}

fn validate_blocks_capabilities(
    blocks: &[ContentBlock],
    capabilities: &ModelCapabilities,
) -> Result<(), LoomError> {
    for block in blocks {
        match block {
            ContentBlock::Media {
                kind, media_type, ..
            } => {
                let modality = media_kind_to_modality(*kind);
                if !capabilities.supports_input(modality) {
                    return Err(LoomError::new(
                        ErrorKind::UnsupportedMedia,
                        format!(
                            "model does not support {} input required by {media_type}",
                            modality.name()
                        ),
                    )
                    .with_phase(ErrorPhase::Setup));
                }
            }
            ContentBlock::ToolResult { content, .. } => {
                validate_blocks_capabilities(content, capabilities)?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelPricing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_million: Option<f64>,
}

impl ModelPricing {
    /// Estimated cost in USD for one request; unknown prices contribute zero
    /// so partial pricing tables stay usable.
    pub fn estimate_cost(&self, usage: &Usage) -> f64 {
        let input = usage.input_tokens as f64 * self.input_per_million.unwrap_or(0.0);
        let output = usage.output_tokens as f64 * self.output_per_million.unwrap_or(0.0);
        let cache_read = usage.cache_read_input_tokens.unwrap_or(0) as f64
            * self.cache_read_per_million.unwrap_or(0.0);
        let cache_write = usage.cache_creation_input_tokens.unwrap_or(0) as f64
            * self.cache_write_per_million.unwrap_or(0.0);
        (input + output + cache_read + cache_write) / 1e6
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub context_window: usize,
    pub max_output_tokens: usize,
    #[serde(default)]
    pub input_modalities: Vec<Modality>,
    #[serde(default)]
    pub output_modalities: Vec<Modality>,
    #[serde(default)]
    pub tool_call: bool,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default)]
    pub prompt_caching: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
}

impl ModelCapabilities {
    pub fn supports_input(&self, modality: Modality) -> bool {
        self.input_modalities.contains(&modality)
    }

    pub fn estimate_cost(&self, usage: &Usage) -> Option<f64> {
        self.pricing
            .as_ref()
            .map(|pricing| pricing.estimate_cost(usage))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
    pub declared: ModelCapabilities,
    pub effective: ModelCapabilities,
}

impl ModelInfo {
    pub fn new(
        id: impl Into<String>,
        provider: impl Into<String>,
        capabilities: ModelCapabilities,
    ) -> Self {
        Self {
            id: id.into(),
            provider: provider.into(),
            declared: capabilities.clone(),
            effective: capabilities,
        }
    }

    /// Override the runtime capabilities (e.g. after config clamping) while
    /// keeping the catalog's declared capabilities for diagnostics.
    pub fn with_effective(mut self, effective: ModelCapabilities) -> Self {
        self.effective = effective;
        self
    }

    pub fn declared_capabilities(&self) -> &ModelCapabilities {
        &self.declared
    }

    pub fn effective_capabilities(&self) -> &ModelCapabilities {
        &self.effective
    }
}

#[derive(Debug, Clone, Default)]
pub struct ModelCatalog {
    models: Vec<ModelInfo>,
}

impl ModelCatalog {
    pub fn builtin() -> Self {
        let mut catalog = Self::new();
        for (id, provider, capabilities) in [
            (
                "claude-sonnet-4-5",
                "anthropic",
                anthropic_capabilities(
                    200_000,
                    64_000,
                    ModelPricing {
                        input_per_million: Some(3.0),
                        output_per_million: Some(15.0),
                        cache_read_per_million: Some(0.3),
                        cache_write_per_million: Some(3.75),
                    },
                ),
            ),
            (
                "claude-haiku-4-5",
                "anthropic",
                anthropic_capabilities(
                    200_000,
                    64_000,
                    ModelPricing {
                        input_per_million: Some(1.0),
                        output_per_million: Some(5.0),
                        cache_read_per_million: Some(0.1),
                        cache_write_per_million: Some(1.25),
                    },
                ),
            ),
            (
                "claude-opus-4-1",
                "anthropic",
                anthropic_capabilities(
                    200_000,
                    32_000,
                    ModelPricing {
                        input_per_million: Some(15.0),
                        output_per_million: Some(75.0),
                        cache_read_per_million: Some(1.5),
                        cache_write_per_million: Some(18.75),
                    },
                ),
            ),
            (
                "gpt-4o",
                "openai",
                openai_capabilities(
                    128_000,
                    16_384,
                    ModelPricing {
                        input_per_million: Some(2.5),
                        output_per_million: Some(10.0),
                        cache_read_per_million: Some(1.25),
                        cache_write_per_million: None,
                    },
                ),
            ),
            (
                "gpt-4o-mini",
                "openai",
                openai_capabilities(
                    128_000,
                    16_384,
                    ModelPricing {
                        input_per_million: Some(0.15),
                        output_per_million: Some(0.6),
                        cache_read_per_million: Some(0.075),
                        cache_write_per_million: None,
                    },
                ),
            ),
            (
                "gpt-4.1",
                "openai",
                openai_capabilities(
                    1_047_576,
                    32_768,
                    ModelPricing {
                        input_per_million: Some(2.0),
                        output_per_million: Some(8.0),
                        cache_read_per_million: Some(0.5),
                        cache_write_per_million: None,
                    },
                ),
            ),
        ] {
            catalog.insert(ModelInfo::new(id, provider, capabilities));
        }
        catalog
    }

    pub fn new() -> Self {
        Self { models: Vec::new() }
    }

    pub fn get(&self, id: &str) -> Option<&ModelInfo> {
        self.models.iter().find(|model| model.id == id)
    }

    pub fn insert(&mut self, info: ModelInfo) {
        if let Some(existing) = self.models.iter_mut().find(|model| model.id == info.id) {
            *existing = info;
        } else {
            self.models.push(info);
        }
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.models.len();
        self.models.retain(|model| model.id != id);
        self.models.len() != before
    }

    pub fn len(&self) -> usize {
        self.models.len()
    }

    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &ModelInfo> {
        self.models.iter()
    }
}

fn anthropic_capabilities(
    context_window: usize,
    max_output_tokens: usize,
    pricing: ModelPricing,
) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![Modality::Text, Modality::Image],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: true,
        prompt_caching: true,
        pricing: Some(pricing),
    }
}

fn openai_capabilities(
    context_window: usize,
    max_output_tokens: usize,
    pricing: ModelPricing,
) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![Modality::Text, Modality::Image],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: true,
        pricing: Some(pricing),
    }
}
