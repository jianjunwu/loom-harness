//! Provider adapters for loom-harness.
//!
//! Libraries only *emit* tracing spans and events; the host installs the
//! subscriber and any exporter.

pub mod anthropic;
pub mod catalog;
pub mod images;
pub mod openai;
pub mod openai_responses;
pub mod retry_after;
pub mod sse;

mod errors;

pub use errors::{HTTP_STATUS_DETAIL_KEY, attach_http_status, http_status_of};
mod shared;

pub use anthropic::{
    AnthropicProvider, build_anthropic_request, build_anthropic_request_with_cache,
};
pub use catalog::{
    Modality, ModelCapabilities, ModelCatalog, ModelInfo, ModelPricing, media_kind_to_modality,
    validate_request_capabilities,
};
pub use images::{
    ANTHROPIC_MAX_IMAGE_BYTES, ANTHROPIC_MEDIA_LIMITS, MediaLimits, OPENAI_MAX_IMAGE_BYTES,
    OPENAI_MEDIA_LIMITS, validate_request_images, validate_request_media,
};
pub use openai::{OpenAiProvider, build_openai_request};
pub use openai_responses::{OpenAiResponsesProvider, build_responses_request};
pub use retry_after::{parse_http_date, parse_retry_after};
pub use sse::SseDecoder;
