use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use loom_core::{
    LoomError, ModelParams, ModelProvider, PermissionMode, RetryConfig, ThinkingConfig,
};
use loom_providers::{
    AnthropicProvider, Modality, ModelCapabilities, ModelCatalog, ModelInfo, OpenAiProvider,
};
use loom_session::CompactionConfig;

pub const DEFAULT_MODEL: &str = "claude-sonnet-4-5";
pub const FALLBACK_CONTEXT_WINDOW: usize = 128_000;
pub const FALLBACK_MAX_OUTPUT_TOKENS: usize = 8_192;
pub const DEFAULT_MAX_CONTEXT_IMAGES: usize = 5;
pub const DEFAULT_READ_MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Config {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    #[serde(default)]
    pub params: ModelParams,
    #[serde(default)]
    pub models: BTreeMap<String, ModelOverride>,
    pub compaction: Option<CompactionSettings>,
    /// Project-level resources (`.loom/skills`, `.loom/prompts`) are a trust
    /// boundary; they stay disabled unless explicitly trusted.
    #[serde(default)]
    pub trust_project: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_budget_chars: Option<usize>,
    /// Caps the model/tool turns within a single agent run; omitted means
    /// unbounded turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
    /// Permission mode name; `None` resolves to `bypass` (see
    /// [`resolved_permission_mode`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub retry: RetrySettings,
    #[serde(default)]
    pub tools: ToolsSettings,
    #[serde(default)]
    pub media: MediaSettings,
}

/// `[retry]`: model-call retry policy owned by the core retry middleware.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RetrySettings {
    pub max_retries: Option<u32>,
    pub initial_backoff_ms: Option<u64>,
    pub max_backoff_ms: Option<u64>,
    pub jitter: Option<bool>,
}

impl RetrySettings {
    pub fn resolved(&self) -> RetryConfig {
        let defaults = RetryConfig::default();
        RetryConfig {
            max_retries: self.max_retries.unwrap_or(defaults.max_retries),
            initial_backoff: self
                .initial_backoff_ms
                .map(Duration::from_millis)
                .unwrap_or(defaults.initial_backoff),
            max_backoff: self
                .max_backoff_ms
                .map(Duration::from_millis)
                .unwrap_or(defaults.max_backoff),
            jitter: self.jitter.unwrap_or(defaults.jitter),
        }
    }

    fn merged_with(&self, overlay: &RetrySettings) -> RetrySettings {
        RetrySettings {
            max_retries: overlay.max_retries.or(self.max_retries),
            initial_backoff_ms: overlay.initial_backoff_ms.or(self.initial_backoff_ms),
            max_backoff_ms: overlay.max_backoff_ms.or(self.max_backoff_ms),
            jitter: overlay.jitter.or(self.jitter),
        }
    }
}

/// `[tools]`: default and per-tool timeout overrides in milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolsSettings {
    pub default_timeout_ms: Option<u64>,
    #[serde(default)]
    pub timeouts: BTreeMap<String, u64>,
}

impl ToolsSettings {
    /// Per-tool override wins over `default_timeout_ms`; `None` leaves the
    /// tool's own declared timeout in place.
    pub fn resolve_timeout(&self, tool_name: &str) -> Option<Duration> {
        self.timeouts
            .get(tool_name)
            .copied()
            .or(self.default_timeout_ms)
            .map(Duration::from_millis)
    }

    fn merged_with(&self, overlay: &ToolsSettings) -> ToolsSettings {
        let mut timeouts = self.timeouts.clone();
        for (name, ms) in &overlay.timeouts {
            timeouts.insert(name.clone(), *ms);
        }
        ToolsSettings {
            default_timeout_ms: overlay.default_timeout_ms.or(self.default_timeout_ms),
            timeouts,
        }
    }
}

/// `[media]`: image budget controls for the model-visible context and tools.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MediaSettings {
    pub max_context_images: Option<usize>,
    pub read_max_image_bytes: Option<usize>,
}

impl MediaSettings {
    pub fn resolved_max_context_images(&self) -> usize {
        self.max_context_images
            .unwrap_or(DEFAULT_MAX_CONTEXT_IMAGES)
    }

    pub fn resolved_read_max_image_bytes(&self) -> usize {
        self.read_max_image_bytes
            .unwrap_or(DEFAULT_READ_MAX_IMAGE_BYTES)
    }

    fn merged_with(&self, overlay: &MediaSettings) -> MediaSettings {
        MediaSettings {
            max_context_images: overlay.max_context_images.or(self.max_context_images),
            read_max_image_bytes: overlay.read_max_image_bytes.or(self.read_max_image_bytes),
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ModelOverride {
    pub provider: Option<String>,
    pub context_window: Option<usize>,
    pub max_output_tokens: Option<usize>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CompactionSettings {
    pub reserve_ratio: Option<f64>,
    pub keep_turns: Option<usize>,
}

impl Config {
    /// Layered load: user config at `<home>/.config/loom/config.toml` overlaid by
    /// project `<cwd>/.loom/config.toml`.
    pub fn load(cwd: &Path) -> Result<Config, LoomError> {
        let project = Self::project_config_path(cwd);
        let user = Self::user_config_path();
        Self::load_paths(Some(&project), user.as_deref())
    }

    /// Testable variant with explicit paths (None = skip that layer; files may
    /// not exist).
    pub fn load_paths(project: Option<&Path>, user: Option<&Path>) -> Result<Config, LoomError> {
        let mut config = match user {
            Some(path) => Self::load_file(path)?.unwrap_or_default(),
            None => Config::default(),
        };
        if let Some(path) = project
            && let Some(project_config) = Self::load_file(path)?
        {
            config = config.merged_with(&project_config);
        }
        Ok(config)
    }

    /// Load a single file; Ok(None) if it does not exist.
    pub fn load_file(path: &Path) -> Result<Option<Config>, LoomError> {
        let contents = match std::fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(LoomError::config(format!(
                    "failed to read config file `{}`: {error}",
                    path.display()
                )));
            }
        };
        let config = toml::from_str::<Config>(&contents).map_err(|error| {
            LoomError::config(format!(
                "failed to parse config file `{}`: {error}",
                path.display()
            ))
        })?;
        Ok(Some(config))
    }

    /// `overlay` wins field by field; nested maps merge per field.
    pub fn merged_with(&self, overlay: &Config) -> Config {
        let mut models = self.models.clone();
        for (id, overlay_override) in &overlay.models {
            let merged = match models.get(id) {
                Some(base) => base.merged_with(overlay_override),
                None => overlay_override.clone(),
            };
            models.insert(id.clone(), merged);
        }
        let compaction = match (&self.compaction, &overlay.compaction) {
            (Some(base), Some(overlay)) => Some(base.merged_with(overlay)),
            (Some(base), None) => Some(base.clone()),
            (None, Some(overlay)) => Some(overlay.clone()),
            (None, None) => None,
        };
        Config {
            model: overlay.model.clone().or_else(|| self.model.clone()),
            provider: overlay.provider.clone().or_else(|| self.provider.clone()),
            base_url: overlay.base_url.clone().or_else(|| self.base_url.clone()),
            params: merge_params(&self.params, &overlay.params),
            models,
            compaction,
            // Trust and permission mode are repository-controlled inputs and
            // must never be granted or weakened by the project layer; they come
            // only from the user config layer.
            trust_project: self.trust_project,
            output_budget_chars: overlay.output_budget_chars.or(self.output_budget_chars),
            max_turns: overlay.max_turns.or(self.max_turns),
            permission_mode: self.permission_mode.clone(),
            retry: self.retry.merged_with(&overlay.retry),
            tools: self.tools.merged_with(&overlay.tools),
            media: self.media.merged_with(&overlay.media),
        }
    }

    pub fn user_config_path() -> Option<PathBuf> {
        let home = std::env::var("HOME").ok()?;
        if home.trim().is_empty() {
            return None;
        }
        Some(
            PathBuf::from(home)
                .join(".config")
                .join("loom")
                .join("config.toml"),
        )
    }

    pub fn project_config_path(cwd: &Path) -> PathBuf {
        cwd.join(".loom").join("config.toml")
    }
}

/// Effective permission mode for a config. An omitted mode stays `bypass` so
/// existing configs keep their pre-permission behavior until a host or user
/// opts into prompting explicitly; any configured value must name a builtin
/// mode so typos fail at startup instead of silently allowing/denying calls.
pub fn resolved_permission_mode(config: &Config) -> Result<PermissionMode, LoomError> {
    match &config.permission_mode {
        None => Ok(PermissionMode::new(PermissionMode::BYPASS)),
        Some(value) => {
            let trimmed = value.trim();
            if PermissionMode::BUILTIN_MODES.contains(&trimmed) {
                Ok(PermissionMode::new(trimmed))
            } else {
                Err(LoomError::config(format!(
                    "unknown permission mode: {trimmed}"
                )))
            }
        }
    }
}

impl ModelOverride {
    fn merged_with(&self, overlay: &ModelOverride) -> ModelOverride {
        ModelOverride {
            provider: overlay.provider.clone().or_else(|| self.provider.clone()),
            context_window: overlay.context_window.or(self.context_window),
            max_output_tokens: overlay.max_output_tokens.or(self.max_output_tokens),
        }
    }
}

impl CompactionSettings {
    fn merged_with(&self, overlay: &CompactionSettings) -> CompactionSettings {
        CompactionSettings {
            reserve_ratio: overlay.reserve_ratio.or(self.reserve_ratio),
            keep_turns: overlay.keep_turns.or(self.keep_turns),
        }
    }
}

fn merge_params(base: &ModelParams, overlay: &ModelParams) -> ModelParams {
    let thinking = match (&base.thinking, &overlay.thinking) {
        (Some(base), Some(overlay)) => Some(ThinkingConfig {
            enabled: overlay.enabled,
            budget_tokens: overlay.budget_tokens.or(base.budget_tokens),
        }),
        (Some(base), None) => Some(base.clone()),
        (None, Some(overlay)) => Some(overlay.clone()),
        (None, None) => None,
    };
    ModelParams {
        max_tokens: overlay.max_tokens.or(base.max_tokens),
        temperature: overlay.temperature.or(base.temperature),
        thinking,
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedModel {
    pub model: String,
    pub provider: String,
    pub base_url: Option<String>,
    pub params: ModelParams,
    pub info: ModelInfo,
}

/// Conservative capabilities for models absent from the catalog and config.
fn fallback_capabilities(context_window: usize, max_output_tokens: usize) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: false,
        pricing: None,
    }
}

/// Builtin catalog plus config.model overrides. Declared capabilities stay
/// untouched for builtins; config overrides only clamp the effective values.
pub fn build_catalog(config: &Config) -> ModelCatalog {
    let mut catalog = ModelCatalog::builtin();
    for (id, model_override) in &config.models {
        let info = match catalog.get(id) {
            Some(existing) => {
                let mut info = existing.clone();
                if let Some(provider) = &model_override.provider {
                    info.provider = provider.clone();
                }
                let mut effective = existing.effective.clone();
                if let Some(context_window) = model_override.context_window {
                    effective.context_window = context_window;
                }
                if let Some(max_output_tokens) = model_override.max_output_tokens {
                    effective.max_output_tokens = max_output_tokens;
                }
                info.with_effective(effective)
            }
            None => {
                let provider = model_override
                    .provider
                    .clone()
                    .or_else(|| infer_provider_from_id(id))
                    .unwrap_or_else(|| "unknown".to_string());
                ModelInfo::new(
                    id.clone(),
                    provider,
                    fallback_capabilities(
                        model_override
                            .context_window
                            .unwrap_or(FALLBACK_CONTEXT_WINDOW),
                        model_override
                            .max_output_tokens
                            .unwrap_or(FALLBACK_MAX_OUTPUT_TOKENS),
                    ),
                )
            }
        };
        catalog.insert(info);
    }
    catalog
}

/// Prefix heuristic only.
pub fn infer_provider_from_id(model: &str) -> Option<String> {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("claude") {
        return Some("anthropic".to_string());
    }
    if ["gpt", "o1", "o3", "o4", "chatgpt"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return Some("openai".to_string());
    }
    None
}

fn non_empty(env: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env(key).filter(|value| !value.trim().is_empty())
}

/// Testable resolver with an injected env lookup.
pub fn resolve_model_with_env(
    config: &Config,
    catalog: &ModelCatalog,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedModel, LoomError> {
    let model = non_empty(env, "LOOM_MODEL")
        .or_else(|| {
            config
                .model
                .clone()
                .filter(|model| !model.trim().is_empty())
        })
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());

    let provider = non_empty(env, "LOOM_PROVIDER")
        .or_else(|| {
            config
                .provider
                .clone()
                .filter(|provider| !provider.trim().is_empty())
        })
        .or_else(|| catalog.get(&model).map(|info| info.provider.clone()))
        .or_else(|| infer_provider_from_id(&model))
        .ok_or_else(|| {
            LoomError::config(format!(
                "cannot determine provider for model `{model}`; set `provider` in config or LOOM_PROVIDER"
            ))
        })?;

    let base_url = non_empty(env, "LOOM_BASE_URL")
        .or_else(|| config.base_url.clone().filter(|url| !url.trim().is_empty()));

    let info = catalog.get(&model).cloned().unwrap_or_else(|| {
        ModelInfo::new(
            model.clone(),
            provider.clone(),
            fallback_capabilities(FALLBACK_CONTEXT_WINDOW, FALLBACK_MAX_OUTPUT_TOKENS),
        )
    });

    Ok(ResolvedModel {
        model,
        provider,
        base_url,
        params: config.params.clone(),
        info,
    })
}

pub fn resolve_model(config: &Config, catalog: &ModelCatalog) -> Result<ResolvedModel, LoomError> {
    resolve_model_with_env(config, catalog, &|key| std::env::var(key).ok())
}

/// Build a real provider from the resolved model.
pub fn build_provider(resolved: &ResolvedModel) -> Result<Arc<dyn ModelProvider>, LoomError> {
    match resolved.provider.as_str() {
        "anthropic" => {
            let provider = AnthropicProvider::from_env()?;
            let provider = match &resolved.base_url {
                Some(base_url) => provider.with_base_url(base_url.clone()),
                None => provider,
            };
            Ok(Arc::new(provider))
        }
        "openai" => {
            let provider = OpenAiProvider::from_env()?;
            let provider = match &resolved.base_url {
                Some(base_url) => provider.with_base_url(base_url.clone()),
                None => provider,
            };
            Ok(Arc::new(provider))
        }
        provider => Err(LoomError::config(format!("unknown provider: {provider}"))),
    }
}

pub fn compaction_config(resolved: &ResolvedModel, config: &Config) -> CompactionConfig {
    CompactionConfig {
        context_window: resolved.info.effective.context_window,
        reserve_ratio: config
            .compaction
            .as_ref()
            .and_then(|settings| settings.reserve_ratio)
            .unwrap_or(0.2),
        keep_turns: config
            .compaction
            .as_ref()
            .and_then(|settings| settings.keep_turns)
            .unwrap_or(2),
    }
}
