use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
    pub context_window: usize,
    pub max_output_tokens: usize,
}

#[derive(Debug, Clone, Default)]
pub struct ModelCatalog {
    models: Vec<ModelInfo>,
}

impl ModelCatalog {
    pub fn builtin() -> Self {
        let mut catalog = Self::new();
        for (id, provider, context_window, max_output_tokens) in [
            ("claude-sonnet-4-5", "anthropic", 200_000, 64_000),
            ("claude-haiku-4-5", "anthropic", 200_000, 64_000),
            ("claude-opus-4-1", "anthropic", 200_000, 32_000),
            ("gpt-4o", "openai", 128_000, 16_384),
            ("gpt-4o-mini", "openai", 128_000, 16_384),
            ("gpt-4.1", "openai", 1_047_576, 32_768),
        ] {
            catalog.insert(ModelInfo {
                id: id.to_string(),
                provider: provider.to_string(),
                context_window,
                max_output_tokens,
            });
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
