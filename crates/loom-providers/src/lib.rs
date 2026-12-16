//! Provider adapters for loom-harness.
//!
//! Libraries only *emit* tracing spans and events; the host installs the
//! subscriber and any exporter.

pub mod anthropic;
pub mod catalog;
pub mod images;
pub mod openai;
pub mod sse;

mod errors;
mod shared;

pub use anthropic::{AnthropicProvider, build_anthropic_request};
pub use catalog::{
    Modality, ModelCapabilities, ModelCatalog, ModelInfo, ModelPricing, media_kind_to_modality,
    validate_request_capabilities,
};
pub use images::{
    ANTHROPIC_MAX_IMAGE_BYTES, ANTHROPIC_MEDIA_LIMITS, MediaLimits, OPENAI_MAX_IMAGE_BYTES,
    OPENAI_MEDIA_LIMITS, validate_request_images, validate_request_media,
};
pub use openai::{OpenAiProvider, build_openai_request};
pub use sse::SseDecoder;
