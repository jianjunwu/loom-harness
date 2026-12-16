//! Provider-owned default model catalogs. Each adapter declares the models it
//! ships with; `ModelCatalog::builtin()` composes these definitions.

use crate::anthropic::AnthropicProvider;
use crate::catalog::{ModelInfo, ModelPricing, anthropic_capabilities, openai_capabilities};
use crate::openai::OpenAiProvider;
use crate::openai_responses::OpenAiResponsesProvider;

impl AnthropicProvider {
    pub fn default_models() -> Vec<ModelInfo> {
        vec![
            ModelInfo::new(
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
            ModelInfo::new(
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
            ModelInfo::new(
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
        ]
    }
}

fn openai_default_models() -> Vec<ModelInfo> {
    vec![
        ModelInfo::new(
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
        ModelInfo::new(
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
        ModelInfo::new(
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
    ]
}

impl OpenAiProvider {
    pub fn default_models() -> Vec<ModelInfo> {
        openai_default_models()
    }
}

impl OpenAiResponsesProvider {
    /// Responses uses the same OpenAI model catalog; `ModelCatalog::builtin`
    /// composes and deduplicates by id.
    pub fn default_models() -> Vec<ModelInfo> {
        openai_default_models()
    }
}
