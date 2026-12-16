use std::time::{Duration, SystemTime, UNIX_EPOCH};

use loom_core::{ContentBlock, ErrorKind, ErrorPhase, LoomError, MediaKind, ModelRequest, Usage};
use serde::{Deserialize, Serialize};

use crate::anthropic::AnthropicProvider;
use crate::openai::OpenAiProvider;
use crate::openai_responses::OpenAiResponsesProvider;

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

/// Remote catalog document shape: `{ "models": [ModelInfo, ...] }`. Reuses the
/// `ModelInfo` serde representation so documents round-trip with `ModelCatalog`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CatalogDocument {
    #[serde(default)]
    pub models: Vec<ModelInfo>,
}

/// HTTP cache validators and fetch timestamp carried across catalog refreshes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogCacheState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at_ms: Option<u64>,
}

impl CatalogCacheState {
    /// Optional TTL check: true when a successful fetch was recorded within
    /// `ttl`, letting callers skip a refresh entirely.
    pub fn is_fresh(&self, ttl: Duration) -> bool {
        let Some(fetched_at_ms) = self.fetched_at_ms else {
            return false;
        };
        now_ms().saturating_sub(fetched_at_ms) < duration_ms(ttl)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CatalogMergeStats {
    pub added: usize,
    pub replaced: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogRefreshOutcome {
    Updated(CatalogMergeStats),
    NotModified,
}

#[derive(Debug, Clone, Default)]
pub struct ModelCatalog {
    models: Vec<ModelInfo>,
}

impl ModelCatalog {
    /// Builtin catalog composed from each adapter's owned default models.
    /// Duplicate ids (OpenAI Chat and Responses share ids) collapse via insert.
    pub fn builtin() -> Self {
        let mut catalog = Self::new();
        for info in AnthropicProvider::default_models()
            .into_iter()
            .chain(OpenAiProvider::default_models())
            .chain(OpenAiResponsesProvider::default_models())
        {
            catalog.insert(info);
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

    /// Merge a catalog document into this catalog. Entries replace existing
    /// definitions with the same id, so a refreshed document overrides builtin
    /// definitions; callers can apply app/config overrides afterwards with
    /// `insert`.
    pub fn merge_document(&mut self, document: &CatalogDocument) -> CatalogMergeStats {
        let mut stats = CatalogMergeStats::default();
        for info in &document.models {
            if self.models.iter().any(|model| model.id == info.id) {
                stats.replaced += 1;
            } else {
                stats.added += 1;
            }
            self.insert(info.clone());
        }
        stats
    }

    /// Fetch a catalog document over HTTP with conditional GET validators from
    /// `cache_state`. A 304 response returns `NotModified` without touching the
    /// catalog; malformed JSON or HTTP failures return a structured error and
    /// leave both the catalog and cache state unchanged.
    pub async fn refresh_from_url(
        &mut self,
        url: &str,
        client: &reqwest::Client,
        cache_state: &mut CatalogCacheState,
    ) -> Result<CatalogRefreshOutcome, LoomError> {
        let mut request = client.get(url);
        if let Some(etag) = &cache_state.etag {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if let Some(last_modified) = &cache_state.last_modified {
            request = request.header(reqwest::header::IF_MODIFIED_SINCE, last_modified);
        }
        let response = request
            .send()
            .await
            .map_err(|error| crate::errors::classify_transport_error("catalog", &error))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_MODIFIED {
            // RFC 9110 allows 304 responses to carry refreshed validators; keep
            // them so the next conditional request sends the latest values.
            if let Some(etag) = header_string(response.headers(), reqwest::header::ETAG) {
                cache_state.etag = Some(etag);
            }
            if let Some(last_modified) =
                header_string(response.headers(), reqwest::header::LAST_MODIFIED)
            {
                cache_state.last_modified = Some(last_modified);
            }
            cache_state.fetched_at_ms = Some(now_ms());
            return Ok(CatalogRefreshOutcome::NotModified);
        }
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let body = response.text().await.unwrap_or_default();
            return Err(crate::errors::classify_http_error(
                "catalog",
                status,
                retry_after.as_deref(),
                &body,
            ));
        }
        let etag = header_string(response.headers(), reqwest::header::ETAG);
        let last_modified = header_string(response.headers(), reqwest::header::LAST_MODIFIED);
        let body = response
            .text()
            .await
            .map_err(|error| crate::errors::classify_stream_read_error("catalog", &error))?;
        let document: CatalogDocument = serde_json::from_str(&body).map_err(|error| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("catalog document is not valid JSON: {error}"),
            )
            .with_phase(ErrorPhase::Setup)
        })?;
        let stats = self.merge_document(&document);
        cache_state.etag = etag;
        cache_state.last_modified = last_modified;
        cache_state.fetched_at_ms = Some(now_ms());
        Ok(CatalogRefreshOutcome::Updated(stats))
    }
}

fn header_string(
    headers: &reqwest::header::HeaderMap,
    name: reqwest::header::HeaderName,
) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn anthropic_capabilities(
    context_window: usize,
    max_output_tokens: usize,
    pricing: ModelPricing,
) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![Modality::Text, Modality::Image, Modality::File],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: true,
        prompt_caching: true,
        pricing: Some(pricing),
    }
}

pub(crate) fn openai_capabilities(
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
