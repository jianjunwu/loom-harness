//! User-layer `[ui.notifications]` config parsing and validation.

use loom_core::LoomError;
use loom_tui::{
    NotificationCondition, NotificationMethodSetting, NotificationMode, NotificationPassthrough,
    NotificationSettings,
};

use super::Config;

/// Raw `[ui.notifications]` values from the user config layer.
///
/// Fields stay unvalidated strings here so configuration loading accepts them
/// and [`resolved_ui_notifications`] reports a config error for unknown names
/// at frontend startup instead of silently falling back.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UiNotificationsSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passthrough: Option<String>,
}

impl UiNotificationsSettings {
    /// True when no `[ui.notifications]` key is configured.
    pub fn is_empty(&self) -> bool {
        self.mode.is_none()
            && self.condition.is_none()
            && self.method.is_none()
            && self.passthrough.is_none()
    }
}

/// Resolve validated notification settings from the user-layer `[ui]` config.
///
/// Absent values keep the defaults (`mode = auto`, `condition = unfocused`,
/// `method = auto`, `passthrough = auto`); unknown values fail with a config
/// error naming the normalized value.
pub fn resolved_ui_notifications(config: &Config) -> Result<NotificationSettings, LoomError> {
    let raw = &config.ui.notifications;
    let mut settings = NotificationSettings::default();
    if let Some(value) = &raw.mode {
        settings.mode = NotificationMode::parse(value).ok_or_else(|| {
            LoomError::config(format!(
                "unknown ui notifications mode: {}",
                normalized(value)
            ))
        })?;
    }
    if let Some(value) = &raw.condition {
        settings.condition = NotificationCondition::parse(value).ok_or_else(|| {
            LoomError::config(format!(
                "unknown ui notifications condition: {}",
                normalized(value)
            ))
        })?;
    }
    if let Some(value) = &raw.method {
        settings.method = NotificationMethodSetting::parse(value).ok_or_else(|| {
            LoomError::config(format!(
                "unknown ui notifications method: {}",
                normalized(value)
            ))
        })?;
    }
    if let Some(value) = &raw.passthrough {
        settings.passthrough = NotificationPassthrough::parse(value).ok_or_else(|| {
            LoomError::config(format!(
                "unknown ui notifications passthrough: {}",
                normalized(value)
            ))
        })?;
    }
    Ok(settings)
}

fn normalized(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}
