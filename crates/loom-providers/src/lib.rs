//! Provider adapters for loom-harness.
//!
//! Libraries only *emit* tracing spans and events; the host installs the
//! subscriber and any exporter.

pub mod anthropic;
pub mod auth;
pub mod catalog;
pub mod images;
pub mod openai;
pub mod openai_responses;
mod openai_responses_stream;
pub mod retry_after;
pub mod sse;
pub mod tokens;

mod defaults;
mod errors;
mod params;
mod shared;

pub use anthropic::{
    AnthropicProvider, build_anthropic_request, build_anthropic_request_with_cache,
};
pub use auth::{
    AuthMode, AuthStyle, CredentialStore, MemoryCredentialStore, OAuthConfig, OAuthToken,
    ProviderAuth,
};
pub use catalog::{
    CatalogCacheState, CatalogDocument, CatalogMergeStats, CatalogRefreshOutcome, Modality,
    ModelCapabilities, ModelCatalog, ModelInfo, ModelPricing, media_kind_to_modality,
    validate_request_capabilities,
};
pub use errors::{HTTP_STATUS_DETAIL_KEY, attach_http_status, http_status_of};
pub use images::{
    ANTHROPIC_MAX_IMAGE_BYTES, ANTHROPIC_MEDIA_LIMITS, MediaLimits, OPENAI_MAX_IMAGE_BYTES,
    OPENAI_MEDIA_LIMITS, validate_request_images, validate_request_media,
};
pub use openai::{OpenAiProvider, build_openai_request};
pub use openai_responses::{OpenAiResponsesProvider, build_responses_request};
pub use retry_after::{parse_http_date, parse_retry_after};
pub use sse::SseDecoder;
pub use tokens::{
    AUDIO_TOKEN_ESTIMATE, CHARS_PER_TOKEN_ESTIMATE, FILE_TOKEN_ESTIMATE, HeuristicTokenCounter,
    IMAGE_TOKEN_ESTIMATE, TokenCounter, TokenEstimate, VIDEO_TOKEN_ESTIMATE,
    estimate_request_tokens,
};
