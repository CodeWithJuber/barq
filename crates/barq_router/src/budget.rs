use crate::error::RouterError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Anthropic,
    OpenAi,
    Gemini,
    Local,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadRole {
    InlineTabPrediction,
    FastApply,
    DeepPlanning,
    AirGappedLocal,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelRoute {
    pub role: WorkloadRole,
    pub provider: ProviderKind,
    pub model_id: String,
    pub allow_weak_retry: bool,
}

pub fn route_for_role(role: WorkloadRole, air_gapped: bool) -> ModelRoute {
    if air_gapped {
        let model_id = match role {
            WorkloadRole::InlineTabPrediction => "zeta-2.1-local",
            WorkloadRole::FastApply => "aixapply-rl-local",
            WorkloadRole::DeepPlanning | WorkloadRole::AirGappedLocal => "qwen3-32b-local",
        };
        return ModelRoute {
            role,
            provider: ProviderKind::Local,
            model_id: model_id.to_string(),
            // Never route complex refactors into cheap retry loops.
            allow_weak_retry: false,
        };
    }

    match role {
        WorkloadRole::InlineTabPrediction => ModelRoute {
            role,
            provider: ProviderKind::Local,
            model_id: "zeta-2.1".to_string(),
            allow_weak_retry: false,
        },
        WorkloadRole::FastApply => ModelRoute {
            role,
            provider: ProviderKind::OpenAi,
            model_id: "fast-apply-specialized".to_string(),
            allow_weak_retry: false,
        },
        WorkloadRole::DeepPlanning => ModelRoute {
            role,
            provider: ProviderKind::Anthropic,
            model_id: "claude-opus".to_string(),
            allow_weak_retry: false,
        },
        WorkloadRole::AirGappedLocal => ModelRoute {
            role,
            provider: ProviderKind::Local,
            model_id: "qwen3-32b-local".to_string(),
            allow_weak_retry: false,
        },
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnUsage {
    pub stage: String,
    pub input_tokens: u64,
    pub cached_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub thinking_tokens: u64,
}

pub fn estimate_turn_cost_usd(provider: ProviderKind, usage: &TurnUsage) -> f64 {
    let (input_per_m, cached_read_per_m, cache_write_per_m, output_per_m) = match provider {
        ProviderKind::Anthropic => (3.00, 0.30, 3.75, 15.00),
        ProviderKind::OpenAi => (2.50, 0.25, 2.50, 10.00),
        ProviderKind::Gemini => (1.25, 0.125, 1.25, 5.00),
        ProviderKind::Local => return 0.0,
    };

    let uncached_input = usage.input_tokens.saturating_sub(usage.cached_read_tokens);
    let total_output_and_thinking = usage.output_tokens + usage.thinking_tokens;

    (uncached_input as f64 * input_per_m
        + usage.cached_read_tokens as f64 * cached_read_per_m
        + usage.cache_write_tokens as f64 * cache_write_per_m
        + total_output_and_thinking as f64 * output_per_m)
        / 1_000_000.0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillCarryItem {
    pub name: String,
    pub bytes: usize,
    pub estimated_tokens: usize,
    pub exceeds_budget: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillCarryReport {
    pub total_tokens: usize,
    pub warn_threshold_tokens: usize,
    pub skills: Vec<SkillCarryItem>,
    pub oversized_skills: Vec<String>,
}

pub fn audit_skill_carry(
    skills: &[(&str, &str)],
    warn_threshold_tokens: usize,
) -> Result<SkillCarryReport, RouterError> {
    if warn_threshold_tokens == 0 {
        return Err(RouterError::InvalidSkillAudit(
            "warn_threshold_tokens must be greater than zero".to_string(),
        ));
    }
    let mut items = Vec::with_capacity(skills.len());
    let mut oversized_skills = Vec::new();
    let mut total_tokens = 0usize;

    for (name, body) in skills {
        let estimated_tokens = body.len().div_ceil(4);
        total_tokens += estimated_tokens;
        let exceeds_budget = estimated_tokens > warn_threshold_tokens;
        if exceeds_budget {
            oversized_skills.push((*name).to_string());
        }
        items.push(SkillCarryItem {
            name: (*name).to_string(),
            bytes: body.len(),
            estimated_tokens,
            exceeds_budget,
        });
    }

    Ok(SkillCarryReport {
        total_tokens,
        warn_threshold_tokens,
        skills: items,
        oversized_skills,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PreRunCostEstimate {
    pub provider: ProviderKind,
    pub estimated_input_tokens: u64,
    pub min_output_tokens: u64,
    pub max_output_tokens: u64,
    pub min_usd: f64,
    pub max_usd: f64,
    pub remaining_task_usd: f64,
    pub remaining_daily_usd: f64,
    pub would_exceed_cap: bool,
}

impl PreRunCostEstimate {
    /// Re-prices the estimate at one model's own per-million USD prices. The token counts and
    /// the remaining room are kept; `provider` still names the table the estimate started from.
    pub fn priced_at(mut self, input_per_million: f64, output_per_million: f64) -> Self {
        let input_usd = self.estimated_input_tokens as f64 * input_per_million;
        self.min_usd =
            (input_usd + self.min_output_tokens as f64 * output_per_million) / 1_000_000.0;
        self.max_usd =
            (input_usd + self.max_output_tokens as f64 * output_per_million) / 1_000_000.0;
        self.would_exceed_cap =
            self.max_usd > self.remaining_task_usd || self.max_usd > self.remaining_daily_usd;
        self
    }
}

/// Default per-task cap in USD. Every consumer (cockpit meter, launchpad row, daemon breaker,
/// `assets/settings/default.json`) must read this value, never its own literal.
pub const DEFAULT_TASK_LIMIT_USD: f64 = 5.0;
pub const DEFAULT_DAILY_LIMIT_USD: f64 = 25.0;
/// Percent of a cap at which the UI warns. The hard stop stays at 100%.
pub const DEFAULT_ALERT_PERCENT: u8 = 80;

fn default_alert_percent() -> u8 {
    DEFAULT_ALERT_PERCENT
}

/// The one set of spend caps. Invalid values are rejected with a typed error, never clamped.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BudgetCaps {
    pub task_usd: f64,
    pub daily_usd: f64,
    pub alert_percent: u8,
}

impl Default for BudgetCaps {
    fn default() -> Self {
        Self {
            task_usd: DEFAULT_TASK_LIMIT_USD,
            daily_usd: DEFAULT_DAILY_LIMIT_USD,
            alert_percent: DEFAULT_ALERT_PERCENT,
        }
    }
}

impl BudgetCaps {
    pub fn new(task_usd: f64, daily_usd: f64, alert_percent: u8) -> Result<Self, RouterError> {
        if !task_usd.is_finite() || !daily_usd.is_finite() || task_usd <= 0.0 || daily_usd <= 0.0 {
            return Err(RouterError::InvalidBudget(
                "budget caps must be positive numbers".to_string(),
            ));
        }
        if daily_usd < task_usd {
            return Err(RouterError::InvalidBudget(format!(
                "daily cap ${daily_usd:.2} must be at least the task cap ${task_usd:.2}"
            )));
        }
        if !(1..=100).contains(&alert_percent) {
            return Err(RouterError::InvalidBudget(
                "alert percent must be between 1 and 100".to_string(),
            ));
        }
        Ok(Self {
            task_usd,
            daily_usd,
            alert_percent,
        })
    }

    /// The environment variables the daemon reads its caps from, so every caller that launches
    /// the daemon formats them the same way.
    pub fn env_pairs(&self) -> [(&'static str, String); 3] {
        [
            ("BARQ_BUDGET_TASK_USD", format!("{:.2}", self.task_usd)),
            ("BARQ_BUDGET_DAILY_USD", format!("{:.2}", self.daily_usd)),
            ("BARQ_BUDGET_ALERT_PERCENT", self.alert_percent.to_string()),
        ]
    }

    /// Fills unset values from the defaults, then validates the whole set.
    pub fn from_optional(
        task_usd: Option<f64>,
        daily_usd: Option<f64>,
        alert_percent: Option<u8>,
    ) -> Result<Self, RouterError> {
        let defaults = Self::default();
        Self::new(
            task_usd.unwrap_or(defaults.task_usd),
            daily_usd.unwrap_or(defaults.daily_usd),
            alert_percent.unwrap_or(defaults.alert_percent),
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardBudgetBreaker {
    pub per_task_limit_usd: f64,
    pub daily_limit_usd: f64,
    #[serde(default = "default_alert_percent")]
    pub alert_percent: u8,
    pub task_spent_usd: f64,
    pub daily_spent_usd: f64,
    pub total_thinking_tokens: u64,
    pub turns_recorded: usize,
}

impl HardBudgetBreaker {
    pub fn from_caps(caps: &BudgetCaps) -> Result<Self, RouterError> {
        let mut breaker = Self::new(caps.task_usd, caps.daily_usd)?;
        breaker.alert_percent = caps.alert_percent;
        Ok(breaker)
    }

    pub fn new(per_task_limit_usd: f64, daily_limit_usd: f64) -> Result<Self, RouterError> {
        if per_task_limit_usd <= 0.0 || daily_limit_usd <= 0.0 {
            return Err(RouterError::InvalidBudget(
                "budget limits must be positive".to_string(),
            ));
        }
        Ok(Self {
            per_task_limit_usd,
            daily_limit_usd,
            alert_percent: DEFAULT_ALERT_PERCENT,
            task_spent_usd: 0.0,
            daily_spent_usd: 0.0,
            total_thinking_tokens: 0,
            turns_recorded: 0,
        })
    }

    pub fn estimate_pre_run(
        &self,
        provider: ProviderKind,
        prompt_chars: usize,
        context_chars: usize,
        max_output_tokens: u64,
    ) -> PreRunCostEstimate {
        let estimated_input_tokens = prompt_chars.saturating_add(context_chars).div_ceil(4) as u64;
        let max_output_tokens = max_output_tokens.max(64);
        let min_output_tokens = (max_output_tokens / 4).max(16);
        let min_usd = estimate_turn_cost_usd(
            provider,
            &TurnUsage {
                stage: "pre_run_min".to_string(),
                input_tokens: estimated_input_tokens,
                cached_read_tokens: 0,
                cache_write_tokens: 0,
                output_tokens: min_output_tokens,
                thinking_tokens: 0,
            },
        );
        let max_usd = estimate_turn_cost_usd(
            provider,
            &TurnUsage {
                stage: "pre_run_max".to_string(),
                input_tokens: estimated_input_tokens,
                cached_read_tokens: 0,
                cache_write_tokens: 0,
                output_tokens: max_output_tokens,
                thinking_tokens: 0,
            },
        );
        let remaining_task_usd = (self.per_task_limit_usd - self.task_spent_usd).max(0.0);
        let remaining_daily_usd = (self.daily_limit_usd - self.daily_spent_usd).max(0.0);
        let would_exceed_cap = self.task_spent_usd + max_usd > self.per_task_limit_usd
            || self.daily_spent_usd + max_usd > self.daily_limit_usd;

        PreRunCostEstimate {
            provider,
            estimated_input_tokens,
            min_output_tokens,
            max_output_tokens,
            min_usd,
            max_usd,
            remaining_task_usd,
            remaining_daily_usd,
            would_exceed_cap,
        }
    }

    pub fn check_pre_run_estimate(&self, estimate: &PreRunCostEstimate) -> Result<(), RouterError> {
        self.check_before_dispatch(estimate.max_usd)
    }

    /// Deterministic pre-dispatch gate executed before every LLM call (`forge budget --hard`).
    pub fn check_before_dispatch(&self, estimated_next_usd: f64) -> Result<(), RouterError> {
        if self.task_spent_usd + estimated_next_usd > self.per_task_limit_usd {
            return Err(RouterError::BudgetExceeded {
                scope: "per_task".to_string(),
                spent_usd: self.task_spent_usd + estimated_next_usd,
                limit_usd: self.per_task_limit_usd,
            });
        }
        if self.daily_spent_usd + estimated_next_usd > self.daily_limit_usd {
            return Err(RouterError::BudgetExceeded {
                scope: "daily".to_string(),
                spent_usd: self.daily_spent_usd + estimated_next_usd,
                limit_usd: self.daily_limit_usd,
            });
        }
        Ok(())
    }

    /// Charge a cost already known in USD, e.g. an estimate while a provider reports no usage.
    pub fn record_cost(&mut self, cost_usd: f64) {
        self.task_spent_usd += cost_usd;
        self.daily_spent_usd += cost_usd;
        self.turns_recorded += 1;
    }

    pub fn record_usage(&mut self, provider: ProviderKind, usage: &TurnUsage) -> f64 {
        let cost = estimate_turn_cost_usd(provider, usage);
        self.task_spent_usd += cost;
        self.daily_spent_usd += cost;
        self.total_thinking_tokens += usage.thinking_tokens;
        self.turns_recorded += 1;
        cost
    }
}
