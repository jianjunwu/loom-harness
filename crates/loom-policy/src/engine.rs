use loom_core::{PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest};
use serde::{Deserialize, Serialize};

use crate::danger::dangerous_command_reason;

/// Explicit policy rule. Rules are evaluated in order before mode-based
/// fallback so hosts can carve out exceptions (for example allow a known-safe
/// shell command without prompting).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_contains: Option<String>,
    pub decision: PermissionDecision,
}

impl PermissionRule {
    pub fn new(tool: impl Into<String>, decision: PermissionDecision) -> Self {
        Self {
            tool: tool.into(),
            argument_contains: None,
            decision,
        }
    }

    pub fn with_argument_contains(mut self, pattern: impl Into<String>) -> Self {
        self.argument_contains = Some(pattern.into());
        self
    }

    fn matches(&self, request: &PermissionRequest) -> bool {
        if self.tool != "*" && self.tool != request.tool_name {
            return false;
        }
        let Some(pattern) = &self.argument_contains else {
            return true;
        };
        let serialized = serde_json::to_string(&request.arguments).unwrap_or_default();
        serialized.contains(pattern.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct PolicyEngine {
    mode: PermissionMode,
    rules: Vec<PermissionRule>,
}

impl PolicyEngine {
    pub fn new(mode: PermissionMode) -> Self {
        Self {
            mode,
            rules: Vec::new(),
        }
    }

    pub fn with_rules(mode: PermissionMode, rules: Vec<PermissionRule>) -> Self {
        Self { mode, rules }
    }

    pub fn with_rule(mut self, rule: PermissionRule) -> Self {
        self.rules.push(rule);
        self
    }

    pub fn mode(&self) -> &PermissionMode {
        &self.mode
    }

    pub fn set_mode(&mut self, mode: PermissionMode) {
        self.mode = mode;
    }

    pub fn rules(&self) -> &[PermissionRule] {
        &self.rules
    }

    fn fallback(&self, request: &PermissionRequest) -> PermissionDecision {
        let mode = self.mode.as_str();
        if mode == PermissionMode::BYPASS {
            return PermissionDecision::allow();
        }
        if let Some(reason) = dangerous_command_reason(&request.arguments) {
            return PermissionDecision::ask(format!("dangerous command: {reason}"));
        }
        if request.is_read_only {
            return PermissionDecision::allow();
        }
        let ask_reason = format!("tool `{}` requires approval", request.tool_name);
        if mode == PermissionMode::DONT_ASK {
            return PermissionDecision::deny(format!(
                "tool `{}` requires approval (dont-ask mode)",
                request.tool_name
            ));
        }
        if mode == PermissionMode::ACCEPT_EDITS
            && matches!(request.tool_name.as_str(), "write" | "edit" | "apply_patch")
        {
            return PermissionDecision::allow();
        }
        PermissionDecision::ask(ask_reason)
    }

    fn apply_mode(&self, decision: PermissionDecision) -> PermissionDecision {
        match decision {
            PermissionDecision::Ask { reason } => match self.mode.as_str() {
                PermissionMode::BYPASS => PermissionDecision::allow(),
                PermissionMode::DONT_ASK => PermissionDecision::deny(reason),
                _ => PermissionDecision::ask(reason),
            },
            other => other,
        }
    }
}

impl PermissionPolicy for PolicyEngine {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        let decision = self
            .rules
            .iter()
            .find(|rule| rule.matches(request))
            .map(|rule| rule.decision.clone())
            .unwrap_or_else(|| self.fallback(request));
        // A broad allow rule must not wave through a dangerous command: the
        // heuristic escalates any remaining Allow/Ask unless a rule explicitly
        // denies. Bypass mode deliberately skips the heuristic.
        let decision = if self.mode.as_str() != PermissionMode::BYPASS
            && let Some(reason) = dangerous_command_reason(&request.arguments)
        {
            match decision {
                PermissionDecision::Allow => {
                    PermissionDecision::ask(format!("dangerous command: {reason}"))
                }
                other => other,
            }
        } else {
            decision
        };
        self.apply_mode(decision)
    }
}
