//! User-layer `[ui]` mouse capture and copy-on-select config parsing.

use loom_core::LoomError;
use loom_tui::{MouseMode, MouseSettings};

use super::Config;

/// Resolve validated mouse settings from the user-layer `[ui]` config.
///
/// Absent values keep the defaults (`mouse = auto`, `copy_on_select = false`);
/// an unknown mouse mode fails with a config error naming the normalized value.
pub fn resolved_ui_mouse(config: &Config) -> Result<MouseSettings, LoomError> {
    let mut settings = MouseSettings::default();
    if let Some(value) = &config.ui.mouse {
        settings.mode = MouseMode::parse(value)
            .ok_or_else(|| LoomError::config(format!("unknown ui mouse: {}", normalized(value))))?;
    }
    if let Some(copy_on_select) = config.ui.copy_on_select {
        settings.copy_on_select = copy_on_select;
    }
    Ok(settings)
}

fn normalized(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}
