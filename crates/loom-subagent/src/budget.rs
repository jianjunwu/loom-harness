//! Shared rollout token budget for a subagent tree.
//!
//! One budget handle is shared by the parent session and every subagent it
//! spawns. Usage is accumulated monotonically for the lifetime of the session;
//! compaction never resets or refunds it.

use std::sync::{Arc, Mutex};

use loom_core::{ErrorKind, LoomError, Usage};

/// Default reminder thresholds never fire; pass explicit thresholds to enable
/// `<rollout_budget>` reminders.
const DEFAULT_WEIGHT: f64 = 1.0;

/// Settings for a shared rollout token budget.
#[derive(Debug, Clone, PartialEq)]
pub struct RolloutBudgetConfig {
    /// Weighted token limit for the whole session tree.
    pub limit_tokens: u64,
    /// When true, exhaustion fails the active agent turn with a non-retryable
    /// budget error. When false, usage is recorded and reminders still fire.
    pub enforce_limit: bool,
    /// Reminder thresholds in weighted tokens remaining. Each threshold must be
    /// at least 1 and strictly below `limit_tokens`.
    pub reminder_at_remaining_tokens: Vec<u64>,
    /// Multiplier applied to `Usage::output_tokens`.
    pub sampling_token_weight: f64,
    /// Multiplier applied to non-cached input tokens.
    ///
    /// Loom normalizes all providers to Anthropic-style usage semantics where
    /// `Usage::input_tokens` already excludes cache read and cache creation
    /// tokens, so this weight applies to `input_tokens` directly.
    pub prefill_token_weight: f64,
}

impl RolloutBudgetConfig {
    /// Build an enforced-limit config with weight 1.0 for sampling and prefill
    /// and no reminders.
    pub fn new(limit_tokens: u64, enforce_limit: bool) -> Self {
        Self {
            limit_tokens,
            enforce_limit,
            reminder_at_remaining_tokens: Vec::new(),
            sampling_token_weight: DEFAULT_WEIGHT,
            prefill_token_weight: DEFAULT_WEIGHT,
        }
    }

    /// Set reminder thresholds in weighted tokens remaining.
    pub fn with_reminders(mut self, thresholds: Vec<u64>) -> Self {
        self.reminder_at_remaining_tokens = thresholds;
        self
    }

    /// Set the sampling (output) and prefill (non-cached input) weights.
    pub fn with_weights(mut self, sampling_token_weight: f64, prefill_token_weight: f64) -> Self {
        self.sampling_token_weight = sampling_token_weight;
        self.prefill_token_weight = prefill_token_weight;
        self
    }

    /// Validate all budget invariants fail-closed.
    pub fn validate(&self) -> Result<(), LoomError> {
        if self.limit_tokens == 0 {
            return Err(LoomError::new(
                ErrorKind::Config,
                "rollout budget limit_tokens must be at least 1",
            ));
        }
        for &threshold in &self.reminder_at_remaining_tokens {
            if threshold == 0 {
                return Err(LoomError::new(
                    ErrorKind::Config,
                    "rollout budget reminder threshold must be at least 1",
                ));
            }
            if threshold >= self.limit_tokens {
                return Err(LoomError::new(
                    ErrorKind::Config,
                    "rollout budget reminder threshold must be less than limit_tokens",
                ));
            }
        }
        for (name, weight) in [
            ("sampling_token_weight", self.sampling_token_weight),
            ("prefill_token_weight", self.prefill_token_weight),
        ] {
            if !weight.is_finite() || weight < 0.0 {
                return Err(LoomError::new(
                    ErrorKind::Config,
                    format!("rollout budget {name} must be finite and non-negative"),
                ));
            }
        }
        Ok(())
    }
}

struct BudgetInner {
    config: RolloutBudgetConfig,
    used_weighted_tokens: Mutex<f64>,
}

/// Cloneable handle to a shared rollout token budget.
///
/// Clones share one accumulator. The accumulator is monotonic: there is no
/// refund or reset, including across compaction and new sessions in the same
/// live session runtime.
#[derive(Clone)]
pub struct RolloutBudget {
    inner: Arc<BudgetInner>,
}

impl RolloutBudget {
    /// Validate `config` and return a shared handle.
    pub fn new(config: RolloutBudgetConfig) -> Result<Arc<Self>, LoomError> {
        config.validate()?;
        Ok(Arc::new(Self {
            inner: Arc::new(BudgetInner {
                config,
                used_weighted_tokens: Mutex::new(0.0),
            }),
        }))
    }

    pub fn config(&self) -> &RolloutBudgetConfig {
        &self.inner.config
    }

    /// Weighted cost of a provider response using normalized loom usage.
    ///
    /// `Usage::input_tokens` is already exclusive of cache read and cache
    /// creation tokens, so non-cached input is `usage.input_tokens` directly.
    pub fn weighted_cost(&self, usage: &Usage) -> f64 {
        let sampling = usage.output_tokens as f64 * self.inner.config.sampling_token_weight;
        let prefill = usage.input_tokens as f64 * self.inner.config.prefill_token_weight;
        let total = sampling + prefill;
        if total.is_nan() {
            0.0
        } else {
            total.min(f64::MAX)
        }
    }

    /// Record cost for a provider response. Returns whether the budget is now
    /// exhausted. Provider-supplied `budget_units` take precedence for that
    /// call because they already reflect the provider's own accounting; without
    /// them, fall back to weighted tokens. Invalid provider units are ignored
    /// by [`Self::record_units`], matching its fail-closed behavior.
    pub fn record_usage(&self, usage: &Usage) -> bool {
        match usage.budget_units {
            Some(units) => self.record_units(units),
            None => self.record_units(self.weighted_cost(usage)),
        }
    }

    /// Record provider-supplied budget units, taking precedence for that call.
    /// NaN, infinite, and negative values are ignored so a bad provider value
    /// cannot corrupt the monotonic accumulator. Finite accumulation saturates
    /// at `f64::MAX` so overflow exhausts an enforced budget.
    pub fn record_units(&self, units: f64) -> bool {
        if units.is_finite() && units >= 0.0 {
            let mut guard = self
                .inner
                .used_weighted_tokens
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let next = *guard + units;
            *guard = if next.is_finite() { next } else { f64::MAX };
        }
        self.is_exhausted()
    }

    pub fn used_weighted_tokens(&self) -> f64 {
        *self
            .inner
            .used_weighted_tokens
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Remaining weighted tokens, floored at zero.
    pub fn remaining_tokens(&self) -> f64 {
        (self.inner.config.limit_tokens as f64 - self.used_weighted_tokens()).max(0.0)
    }

    /// True only when the limit is enforced and used tokens reached it.
    pub fn is_exhausted(&self) -> bool {
        self.inner.config.enforce_limit
            && self.used_weighted_tokens() >= self.inner.config.limit_tokens as f64
    }

    /// Error out when the enforced budget is exhausted. The error is
    /// non-retryable and its message contains `"budget exceeded"`.
    pub fn check_exhausted(&self) -> Result<(), LoomError> {
        if !self.is_exhausted() {
            return Ok(());
        }
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "rollout budget exceeded: used {:.1} of {} weighted tokens",
                self.used_weighted_tokens(),
                self.inner.config.limit_tokens
            ),
        )
        .with_retryable(false))
    }

    /// Highest crossed reminder threshold deterministically.
    ///
    /// Among configured thresholds not above the current remaining tokens
    /// (`remaining <= threshold`), returns the smallest one: the tightest
    /// threshold that has been crossed, which changes as remaining tokens drop
    /// through each configured threshold. Returns `None` when no threshold is
    /// crossed or the list is empty. Advisory budgets still compute reminders.
    pub fn reminder_at_remaining(&self) -> Option<u64> {
        let remaining = self.remaining_tokens();
        self.inner
            .config
            .reminder_at_remaining_tokens
            .iter()
            .copied()
            .filter(|&threshold| remaining <= threshold as f64)
            .min()
    }
}
