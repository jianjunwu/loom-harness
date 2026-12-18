//! Mouse capture preferences, capability resolution, and copy-on-select policy.
//!
//! Mouse reporting is only captured in fullscreen mode. Inline mode keeps the
//! terminal's native selection because committing transcript rows into
//! scrollback would otherwise compete with the terminal's own mouse handling.

use serde::{Deserialize, Serialize};

use crate::term::CapabilityProfile;

/// User preference for fullscreen mouse capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseMode {
    /// Capture only when the detected capability profile supports mouse reporting.
    #[default]
    Auto,
    /// Capture mouse input even on a conservative capability profile.
    On,
    /// Never capture mouse input; terminal-native selection stays usable.
    Off,
}

impl MouseMode {
    /// Parse a mouse mode name, case-insensitively, ignoring surrounding whitespace.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "on" | "enabled" | "true" => Some(Self::On),
            "off" | "disabled" | "false" => Some(Self::Off),
            _ => None,
        }
    }

    /// Canonical lowercase name for configuration and display.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

/// Mouse and selection clipboard settings for the terminal UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MouseSettings {
    /// Mouse capture preference.
    pub mode: MouseMode,
    /// Copy a non-empty mouse selection when the mouse button is released.
    pub copy_on_select: bool,
}

impl MouseSettings {
    /// Create settings with the defaults (`mode = auto`, `copy_on_select = false`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the mouse capture mode.
    pub fn with_mode(mut self, mode: MouseMode) -> Self {
        self.mode = mode;
        self
    }

    /// Set copy-on-select behavior.
    pub fn with_copy_on_select(mut self, copy_on_select: bool) -> Self {
        self.copy_on_select = copy_on_select;
        self
    }
}

/// Mouse settings resolved against a concrete terminal capability profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMouse {
    /// Original settings used for the resolution.
    pub settings: MouseSettings,
    /// Profile after applying the mouse mode override.
    pub profile: CapabilityProfile,
    /// Whether fullscreen sessions should enable mouse reporting.
    pub mouse_reporting: bool,
    /// Whether mouse release copies a non-empty selection.
    pub copy_on_select: bool,
}

/// Resolve mouse capture against a detected profile.
///
/// `auto` follows the detected `mouse_reporting` capability, `on` forces it on,
/// and `off` forces it off. Inline mode never captures regardless of this
/// result; the session checks the active mode separately.
pub fn resolve_mouse(settings: &MouseSettings, profile: &CapabilityProfile) -> ResolvedMouse {
    let mut profile = profile.clone();
    let mouse_reporting = match settings.mode {
        MouseMode::Auto => profile.mouse_reporting,
        MouseMode::On => {
            profile.mouse_reporting = true;
            true
        }
        MouseMode::Off => {
            profile.mouse_reporting = false;
            false
        }
    };
    ResolvedMouse {
        settings: *settings,
        profile,
        mouse_reporting,
        copy_on_select: settings.copy_on_select,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(mouse_reporting: bool) -> CapabilityProfile {
        CapabilityProfile {
            is_tty: true,
            mouse_reporting,
            ..CapabilityProfile::default()
        }
    }

    #[test]
    fn mouse_mode_parses_and_formats_names() {
        assert_eq!(MouseMode::parse("  AUTO "), Some(MouseMode::Auto));
        assert_eq!(MouseMode::parse("on"), Some(MouseMode::On));
        assert_eq!(MouseMode::parse("enabled"), Some(MouseMode::On));
        assert_eq!(MouseMode::parse("false"), Some(MouseMode::Off));
        assert_eq!(MouseMode::parse("bogus"), None);
        assert_eq!(MouseMode::Auto.as_str(), "auto");
        assert_eq!(MouseMode::On.as_str(), "on");
        assert_eq!(MouseMode::Off.as_str(), "off");
    }

    #[test]
    fn resolution_follows_profile_and_overrides() {
        let auto = MouseSettings::new();
        let detected = resolve_mouse(&auto, &profile(true));
        assert!(detected.mouse_reporting);
        assert!(!detected.copy_on_select);
        let conservative = resolve_mouse(&auto, &profile(false));
        assert!(!conservative.mouse_reporting);

        let forced_on = MouseSettings::new().with_mode(MouseMode::On);
        let conservative = resolve_mouse(&forced_on, &profile(false));
        assert!(conservative.mouse_reporting);
        assert!(conservative.profile.mouse_reporting);

        let forced_off = MouseSettings::new().with_mode(MouseMode::Off);
        let detected = resolve_mouse(&forced_off, &profile(true));
        assert!(!detected.mouse_reporting);
        assert!(!detected.profile.mouse_reporting);

        let copy = MouseSettings::new().with_copy_on_select(true);
        assert!(resolve_mouse(&copy, &profile(true)).copy_on_select);
    }
}
