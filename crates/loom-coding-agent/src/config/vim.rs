//! User-layer `[ui]` Vim settings resolution.
//!
//! `vim` and `vim_escape` stay raw in the config layer and are validated when
//! the TUI frontend starts so invalid escape sequences report a config error
//! instead of silently falling back.

use loom_core::LoomError;
use loom_tui::{VimSettings, validate_vim_escape_sequence};

use super::Config;

/// Resolve validated Vim settings from the user-layer `[ui]` config.
pub fn resolved_ui_vim(config: &Config) -> Result<VimSettings, LoomError> {
    let escape_sequence = match &config.ui.vim_escape {
        Some(value) => Some(validate_vim_escape_sequence(value).map_err(LoomError::config)?),
        None => None,
    };
    Ok(VimSettings {
        enabled: config.ui.vim.unwrap_or(false),
        escape_sequence,
    })
}
