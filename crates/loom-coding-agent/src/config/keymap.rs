//! User-layer `[ui.keymap]` config resolution.
//!
//! Raw values stay unvalidated `loom_tui` settings while loading so a bad key,
//! unknown action, or conflict reports a config error with the `ui.keymap`
//! path when the TUI frontend starts.

use loom_core::LoomError;
use loom_tui::{KeyMap, KeymapSettings};

use super::Config;

/// Raw `[ui.keymap]` values keyed by context then action id.
pub type UiKeymapSettings = KeymapSettings;

/// Resolve overrides merged over the built-in keymap.
pub fn resolved_ui_keymap(config: &Config) -> Result<KeyMap, LoomError> {
    config
        .ui
        .keymap
        .resolve()
        .map_err(|error| LoomError::config(error.to_string()))
}
