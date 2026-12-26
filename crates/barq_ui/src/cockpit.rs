use crate::badges::{BadgeVerifyVerdict, GovernanceBadgeView};
use crate::daemon_client::BarqDaemonClient;
use crate::{PauseActiveAgent, StopActiveAgent};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AppContext as _, Context, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled, Window, div, px, rgb,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentRunState {
    Running,
    Paused,
    StoppedByUser,
    StoppedByBudget,
    Failed(String),
}

/// First-class external control gate enforced strictly outside the model (`forge dash` / Dec 2026
/// governance standards: stop/pause, handoff owner, AI disclosure, no blanket confirmations).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExternalControlGate {
    pub state: AgentRunState,
    pub handoff_owner: Option<String>,
    pub ai_disclosure: String,
}

impl Default for ExternalControlGate {
    fn default() -> Self {
        Self {
            state: AgentRunState::Running,
            handoff_owner: None,
            ai_disclosure: "AI-assisted proposal — requires deterministic verification".to_string(),
        }
    }
}

impl ExternalControlGate {
    pub fn pause(&mut self) {
        if self.state == AgentRunState::Running {
            self.state = AgentRunState::Paused;
        }
    }

    pub fn resume(&mut self) -> Result<(), &'static str> {
        match self.state {
            AgentRunState::Paused | AgentRunState::Running => {
                self.state = AgentRunState::Running;
                Ok(())
            }
            AgentRunState::StoppedByUser => Err("cannot resume agent stopped by user"),
            AgentRunState::StoppedByBudget => {
                Err("cannot resume agent stopped by hard budget limit")
            }
            AgentRunState::Failed(_) => Err("cannot resume failed agent without explicit reset"),
        }
    }

    pub fn stop_by_user(&mut self) {
        self.state = AgentRunState::StoppedByUser;
    }

    pub fn stop_by_budget(&mut self) {
        self.state = AgentRunState::StoppedByBudget;
    }

    pub fn can_dispatch_turn(&self) -> bool {
        self.state == AgentRunState::Running
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeActionState {
    Pending,
    Merged,
    Discarded,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeCard {
    pub task_id: String,
    pub branch_name: String,
    pub port: u16,
    pub verify_verdict: String,
    pub lean_warning: bool,
    pub changed_files: Vec<String>,
    pub action_state: WorktreeActionState,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "resolution", rename_all = "snake_case")]
pub enum ConflictResolution {
    Pending,
    AcceptValue { value: String },
    PurgeAll,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConflictQueueItem {
    pub claim_key: String,
    pub competing_values: BTreeMap<String, Vec<String>>,
    pub resolution: ConflictResolution,
}

fn default_daily_limit_usd() -> f64 {
    barq_router::DEFAULT_DAILY_LIMIT_USD
}

fn default_alert_percent() -> u8 {
    barq_router::DEFAULT_ALERT_PERCENT
}

fn default_true() -> bool {
    true
}

pub fn budget_utilization_ratio(spent: f64, limit: f64) -> f64 {
    if !spent.is_finite() || !limit.is_finite() || limit <= 0.0 {
        return 0.0;
    }
    (spent / limit).clamp(0.0, 1.0)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SpendCacheMeter {
    pub task_spent_usd: f64,
    pub per_task_limit_usd: f64,
    #[serde(default)]
    pub daily_spent_usd: f64,
    #[serde(default = "default_daily_limit_usd")]
    pub daily_limit_usd: f64,
    #[serde(default = "default_alert_percent")]
    pub alert_percent: u8,
    pub cache_hit_ratio: f64,
    pub thinking_tokens: u64,
}

impl Default for SpendCacheMeter {
    fn default() -> Self {
        Self {
            task_spent_usd: 0.0,
            per_task_limit_usd: barq_router::DEFAULT_TASK_LIMIT_USD,
            daily_spent_usd: 0.0,
            daily_limit_usd: default_daily_limit_usd(),
            alert_percent: default_alert_percent(),
            cache_hit_ratio: 0.0,
            thinking_tokens: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SakkReceiptBadge {
    pub receipt_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MizanAttestationBadge {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sakk_receipt: Option<SakkReceiptBadge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isnad_grade: Option<String>,
}

impl MizanAttestationBadge {
    pub fn is_empty(&self) -> bool {
        self.sakk_receipt.is_none() && self.isnad_grade.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowStepBadge {
    pub stage: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GuardStatusBadge {
    pub guard: String,
    pub verdict: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForgeCatalogSummary {
    pub skills_count: usize,
    pub crew_count: usize,
    pub guards_count: usize,
    pub commands_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BarqStripSummary {
    pub active_stage: String,
    pub verify_label: String,
    pub guards_blocked: usize,
    pub guards_disabled: usize,
    pub task_spent_usd: f64,
    pub skills_count: usize,
    pub crew_count: usize,
}

impl Default for BarqStripSummary {
    fn default() -> Self {
        Self {
            active_stage: "Ready".to_string(),
            verify_label: "Pending".to_string(),
            guards_blocked: 0,
            guards_disabled: 0,
            task_spent_usd: 0.0,
            skills_count: 0,
            crew_count: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeRiskTier {
    Critical,
    High,
    Medium,
    Low,
}

impl WorktreeRiskTier {
    pub fn label(self) -> &'static str {
        match self {
            Self::Critical => "CRITICAL",
            Self::High => "HIGH",
            Self::Medium => "MEDIUM",
            Self::Low => "LOW",
        }
    }

    pub fn requires_manual_review(self) -> bool {
        !matches!(self, Self::Low)
    }

    pub fn badge_colors(self) -> (u32, u32) {
        match self {
            Self::Critical => (0x3d1c1e, 0xf85149),
            Self::High => (0x3a2c14, 0xf59e0b),
            Self::Medium => (0x1b2b3a, 0x58a6ff),
            Self::Low => (0x0f3d39, 0x14b8a6),
        }
    }
}

pub fn classify_worktree_risk(card: &WorktreeCard) -> WorktreeRiskTier {
    let touches_protected = card.changed_files.iter().any(|path| {
        let lower = path.to_ascii_lowercase();
        lower.ends_with(".env")
            || lower.contains(".env.")
            || lower.contains("migrations/")
            || lower.contains(".github/workflows/")
            || lower.contains(".git/hooks/")
            || lower.contains("secrets")
            || lower.contains("credentials")
            || lower.ends_with(".pem")
            || lower.ends_with(".key")
    });
    if touches_protected {
        return WorktreeRiskTier::Critical;
    }
    let verdict = BadgeVerifyVerdict::from_str_lossy(&card.verify_verdict);
    if matches!(
        verdict,
        BadgeVerifyVerdict::Fail | BadgeVerifyVerdict::Incomplete
    ) || card.lean_warning
    {
        return WorktreeRiskTier::High;
    }
    if matches!(verdict, BadgeVerifyVerdict::NotConfigured) {
        return WorktreeRiskTier::Medium;
    }
    WorktreeRiskTier::Low
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointCard {
    pub thread_id: String,
    pub id: String,
    pub branch_id: String,
    pub label: String,
    pub sha256_short: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedSessionSummary {
    pub session_id: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_goal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checkpoint_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CockpitDaemonSnapshot {
    pub task_spent_usd: f64,
    pub per_task_limit_usd: f64,
    pub daily_spent_usd: f64,
    pub daily_limit_usd: f64,
    #[serde(default = "default_alert_percent")]
    pub alert_percent: u8,
    pub cache_hit_ratio: f64,
    pub thinking_tokens: u64,
    #[serde(default)]
    pub worktrees: Vec<WorktreeCard>,
    #[serde(default)]
    pub conflicts: Vec<ConflictQueueItem>,
    #[serde(default)]
    pub pending_steers: Vec<String>,
    #[serde(default)]
    pub control_state: Option<AgentRunState>,
    #[serde(default)]
    pub mizan_attestation: Option<MizanAttestationBadge>,
    #[serde(default)]
    pub workflow_steps: Vec<WorkflowStepBadge>,
    #[serde(default = "default_true")]
    pub dhikr_memory_enabled: bool,
    #[serde(default)]
    pub checkpoints: Vec<CheckpointCard>,
    #[serde(default)]
    pub persisted_session: Option<PersistedSessionSummary>,
    #[serde(default)]
    pub pre_run_estimate_min_usd: f64,
    #[serde(default)]
    pub pre_run_estimate_max_usd: f64,
}

/// What `barq-daemon budget-status --json` prints: the caps and today's spend, nothing else.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BudgetStatusSnapshot {
    pub task_spent_usd: f64,
    pub per_task_limit_usd: f64,
    pub daily_spent_usd: f64,
    pub daily_limit_usd: f64,
    pub alert_percent: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CockpitState {
    pub meter: SpendCacheMeter,
    pub control: ExternalControlGate,
    pub worktrees: Vec<WorktreeCard>,
    pub conflicts: Vec<ConflictQueueItem>,
    pub pending_steers: Vec<String>,
    #[serde(default)]
    pub steer_draft: String,
    pub last_control_error: Option<String>,
    #[serde(default)]
    pub repo_root: Option<PathBuf>,
    #[serde(default)]
    pub last_refresh_status: Option<String>,
    #[serde(default)]
    pub forge_onboarding: Option<ForgeOnboardingCardState>,
    #[serde(default)]
    pub mizan_attestation: Option<MizanAttestationBadge>,
    #[serde(default)]
    pub workflow_steps: Vec<WorkflowStepBadge>,
    #[serde(default = "default_true")]
    pub dhikr_memory_enabled: bool,
    #[serde(default)]
    pub guard_results: Vec<GuardStatusBadge>,
    #[serde(default)]
    pub guard_policy: barq_forge::GuardPolicy,
    #[serde(default)]
    pub forge_catalog: Option<ForgeCatalogSummary>,
    /// The caps the user configured, mirrored from settings so a budget refresh can hand them to
    /// the daemon. `None` means "use the defaults", exactly as the agent's own daemon does.
    #[serde(default)]
    pub budget_caps: Option<barq_router::BudgetCaps>,
    #[serde(default = "default_true")]
    pub mizan_enabled: bool,
    #[serde(default)]
    pub mizan_key_present: Option<bool>,
    #[serde(default)]
    pub mizan_reachable: Option<bool>,
    #[serde(default)]
    pub mizan_version: Option<String>,
    #[serde(default = "default_mizan_server_url")]
    pub mizan_server_url: String,
    #[serde(default = "default_mizan_mode")]
    pub mizan_mode: String,
    /// Name of the model of the Mizan thread used last, in any window.
    #[serde(default)]
    pub mizan_model: Option<String>,
    #[serde(default = "default_true")]
    pub mizan_show_cost: bool,
    #[serde(default)]
    pub keychain_status: Option<String>,
    #[serde(default)]
    pub mizan_health_status: Option<String>,
    #[serde(default)]
    pub checkpoints: Vec<CheckpointCard>,
    #[serde(default)]
    pub persisted_session: Option<PersistedSessionSummary>,
    #[serde(default)]
    pub pre_run_estimate_min_usd: f64,
    #[serde(default)]
    pub pre_run_estimate_max_usd: f64,
}

fn default_mizan_server_url() -> String {
    "https://mizan.jubershaikh.com".to_string()
}

fn default_mizan_mode() -> String {
    "ask".to_string()
}

impl Default for CockpitState {
    fn default() -> Self {
        Self {
            meter: SpendCacheMeter::default(),
            control: ExternalControlGate::default(),
            worktrees: Vec::new(),
            conflicts: Vec::new(),
            pending_steers: Vec::new(),
            steer_draft: String::new(),
            last_control_error: None,
            repo_root: None,
            last_refresh_status: None,
            forge_onboarding: None,
            mizan_attestation: None,
            workflow_steps: Vec::new(),
            dhikr_memory_enabled: true,
            guard_results: Vec::new(),
            guard_policy: barq_forge::GuardPolicy::default(),
            forge_catalog: None,
            budget_caps: None,
            mizan_enabled: true,
            mizan_key_present: None,
            mizan_reachable: None,
            mizan_version: None,
            mizan_server_url: default_mizan_server_url(),
            mizan_mode: default_mizan_mode(),
            mizan_model: None,
            mizan_show_cost: true,
            keychain_status: None,
            mizan_health_status: None,
            checkpoints: Vec::new(),
            persisted_session: None,
            pre_run_estimate_min_usd: 0.0,
            pre_run_estimate_max_usd: 0.0,
        }
    }
}

/// ForgeKit workspace onboarding, doctor status, and AGENTS.md shadow warnings for the Cockpit.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForgeOnboardingCardState {
    pub repo_root: PathBuf,
    pub forge_dir_present: bool,
    pub consent_pending: bool,
    pub consent_dismissed: bool,
    pub forgekit_version: Option<String>,
    pub node_version: Option<String>,
    pub doctor_summary: Option<String>,
    pub overall_ok: Option<bool>,
    pub cortex_pinned: bool,
    pub cortex_tools_count: usize,
    pub shadow_warnings: Vec<String>,
    pub status_note: Option<String>,
}

impl CockpitState {
    /// Takes only the meter fields, so a budget refresh cannot clobber the worktrees, steers or
    /// control state the Cockpit window owns.
    pub fn apply_budget_status(&mut self, status: &BudgetStatusSnapshot) {
        self.meter.task_spent_usd = status.task_spent_usd;
        self.meter.per_task_limit_usd = status.per_task_limit_usd;
        self.meter.daily_spent_usd = status.daily_spent_usd;
        self.meter.daily_limit_usd = status.daily_limit_usd;
        self.meter.alert_percent = status.alert_percent;
    }

    pub fn apply_daemon_snapshot(&mut self, snapshot: CockpitDaemonSnapshot) {
        self.meter.task_spent_usd = snapshot.task_spent_usd;
        self.meter.per_task_limit_usd = snapshot.per_task_limit_usd;
        self.meter.daily_spent_usd = snapshot.daily_spent_usd;
        self.meter.daily_limit_usd = snapshot.daily_limit_usd;
        self.meter.alert_percent = snapshot.alert_percent;
        self.meter.cache_hit_ratio = snapshot.cache_hit_ratio;
        self.meter.thinking_tokens = snapshot.thinking_tokens;
        self.worktrees = snapshot.worktrees;
        self.conflicts = snapshot.conflicts;
        self.pending_steers = snapshot.pending_steers;
        self.mizan_attestation = snapshot.mizan_attestation.filter(|att| !att.is_empty());
        self.workflow_steps = snapshot.workflow_steps;
        self.dhikr_memory_enabled = snapshot.dhikr_memory_enabled;
        self.checkpoints = snapshot.checkpoints;
        self.persisted_session = snapshot.persisted_session;
        self.pre_run_estimate_min_usd = snapshot.pre_run_estimate_min_usd;
        self.pre_run_estimate_max_usd = snapshot.pre_run_estimate_max_usd;
        if let Some(control_state) = snapshot.control_state {
            self.control.state = control_state;
            self.last_control_error = None;
        }
    }

    pub fn sorted_worktrees_by_risk(&self) -> Vec<(WorktreeRiskTier, &WorktreeCard)> {
        let mut items: Vec<(WorktreeRiskTier, &WorktreeCard)> = self
            .worktrees
            .iter()
            .map(|card| (classify_worktree_risk(card), card))
            .collect();
        items.sort_by_key(|(tier, card)| (*tier, card.task_id.as_str()));
        items
    }

    pub fn status_strip_summary(&self) -> BarqStripSummary {
        let active_stage = self
            .workflow_steps
            .last()
            .map(|step| title_case_stage(&step.stage))
            .unwrap_or_else(|| "Ready".to_string());
        let verify_label = match self.forge_onboarding.as_ref() {
            Some(card) if card.overall_ok == Some(true) => "OK".to_string(),
            Some(card) if card.overall_ok == Some(false) => "ISSUES".to_string(),
            Some(card) if !card.forge_dir_present => "Uninit".to_string(),
            _ => "Pending".to_string(),
        };
        let guards_blocked = self
            .guard_results
            .iter()
            .filter(|item| item.verdict.eq_ignore_ascii_case("block"))
            .count();
        let (skills_count, crew_count) = self
            .forge_catalog
            .as_ref()
            .map(|cat| (cat.skills_count, cat.crew_count))
            .unwrap_or((0, 0));

        BarqStripSummary {
            active_stage,
            verify_label,
            guards_blocked,
            guards_disabled: self.guard_policy.disabled_ids().len(),
            task_spent_usd: self.meter.task_spent_usd,
            skills_count,
            crew_count,
        }
    }

    /// Folds a `barq-daemon mizan-status --json` result into the status strings the UI shows.
    pub fn apply_mizan_status(&mut self, result: Result<serde_json::Value, String>) {
        match result {
            Ok(payload) => {
                let key_present = payload.get("key_present").and_then(|v| v.as_bool());
                let reachable = payload.get("reachable").and_then(|v| v.as_bool());
                let detail = payload
                    .get("detail")
                    .and_then(|v| v.as_str())
                    .unwrap_or("no detail");
                self.mizan_key_present = key_present;
                self.mizan_reachable = reachable;
                self.mizan_version = payload
                    .get("version")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                self.keychain_status = Some(
                    match key_present {
                        Some(true) => "API key found in Keychain",
                        Some(false) => "No API key in Keychain",
                        None => "Keychain status unknown",
                    }
                    .to_string(),
                );
                self.mizan_health_status = Some(if !self.mizan_enabled {
                    "Mizan disabled in settings".to_string()
                } else if reachable == Some(true) {
                    "Server reachable".to_string()
                } else {
                    format!("Server unreachable: {detail}")
                });
            }
            Err(error) => {
                self.mizan_key_present = None;
                self.mizan_reachable = None;
                self.keychain_status = Some("Probe error".to_string());
                self.mizan_health_status = Some(format!("Error: {error}"));
            }
        }
    }

    pub fn apply_daemon_json(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let snapshot: CockpitDaemonSnapshot = serde_json::from_str(json)?;
        self.apply_daemon_snapshot(snapshot);
        Ok(())
    }

    pub fn apply_forge_onboarding(&mut self, status: &barq_forge::ForgeOnboardingStatus) {
        let (prev_dismissed, prev_cortex_pinned, prev_cortex_tools_count) = self
            .forge_onboarding
            .as_ref()
            .filter(|existing| existing.repo_root == status.repo_root)
            .map(|existing| {
                (
                    existing.consent_dismissed,
                    existing.cortex_pinned,
                    existing.cortex_tools_count,
                )
            })
            .unwrap_or((false, false, 0));

        let doctor_summary = status.doctor.as_ref().map(|report| {
            format!(
                "{} passed, {} warned, {} failed ({} total)",
                report.ok_count,
                report.warn_count,
                report.fail_count,
                report.results.len()
            )
        });

        self.repo_root = Some(status.repo_root.clone());
        self.forge_onboarding = Some(ForgeOnboardingCardState {
            repo_root: status.repo_root.clone(),
            forge_dir_present: status.forge_dir_present,
            consent_pending: status.consent_required,
            consent_dismissed: if status.consent_required {
                prev_dismissed
            } else {
                false
            },
            forgekit_version: status
                .doctor
                .as_ref()
                .and_then(|report| report.forgekit_version.clone()),
            node_version: status
                .doctor
                .as_ref()
                .and_then(|report| report.node_version.clone()),
            doctor_summary,
            overall_ok: status.doctor.as_ref().map(|report| report.overall_ok),
            cortex_pinned: prev_cortex_pinned,
            cortex_tools_count: prev_cortex_tools_count,
            shadow_warnings: status.shadow_warnings.clone(),
            status_note: None,
        });
    }

    pub fn apply_forge_cortex_probe(
        &mut self,
        repo_root: &Path,
        probe: &barq_forge::CortexProbeSummary,
    ) {
        let card = self
            .forge_onboarding
            .get_or_insert_with(|| ForgeOnboardingCardState {
                repo_root: repo_root.to_path_buf(),
                forge_dir_present: repo_root.join(".forge").is_dir(),
                consent_pending: !repo_root.join(".forge").is_dir(),
                ..Default::default()
            });
        if card.repo_root == repo_root {
            card.cortex_pinned = true;
            card.cortex_tools_count = probe.tools.len();
        }
    }

    pub fn dismiss_forge_onboarding(&mut self) {
        if let Some(card) = &mut self.forge_onboarding {
            card.consent_dismissed = true;
        }
    }
    pub fn merge_worktree(&mut self, task_id: &str) -> bool {
        if let Some(card) = self.worktrees.iter_mut().find(|card| {
            card.task_id == task_id && card.action_state == WorktreeActionState::Pending
        }) {
            if card.verify_verdict != "PASS" {
                return false;
            }
            card.action_state = WorktreeActionState::Merged;
            true
        } else {
            false
        }
    }

    pub fn merge_worktree_with_feedback(&mut self, task_id: &str) -> bool {
        if self.merge_worktree(task_id) {
            self.last_control_error = None;
            return true;
        }
        if let Some(card) = self.worktrees.iter().find(|card| {
            card.task_id == task_id
                && card.action_state == WorktreeActionState::Pending
                && card.verify_verdict != "PASS"
        }) {
            self.last_control_error = Some(format!(
                "Cannot merge {}: verify verdict is {} (PASS required)",
                task_id, card.verify_verdict
            ));
        }
        false
    }

    pub fn discard_worktree(&mut self, task_id: &str) -> bool {
        if let Some(card) = self.worktrees.iter_mut().find(|card| {
            card.task_id == task_id && card.action_state == WorktreeActionState::Pending
        }) {
            card.action_state = WorktreeActionState::Discarded;
            true
        } else {
            false
        }
    }

    pub fn resolve_conflict(&mut self, claim_key: &str, resolution: ConflictResolution) -> bool {
        if let Some(item) = self
            .conflicts
            .iter_mut()
            .find(|item| item.claim_key == claim_key)
        {
            item.resolution = resolution;
            true
        } else {
            false
        }
    }

    pub fn inject_steer(&mut self, instruction: impl Into<String>) {
        let text = instruction.into();
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            self.pending_steers.push(trimmed.to_string());
        }
    }

    pub fn submit_steer_draft(&mut self) -> Option<String> {
        let trimmed = self.steer_draft.trim().to_string();
        if trimmed.is_empty() {
            return None;
        }
        self.pending_steers.push(trimmed.clone());
        self.steer_draft.clear();
        Some(trimmed)
    }

    pub fn drain_steers(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_steers)
    }
}

pub struct BarqCockpitView {
    pub state: CockpitState,
}

impl BarqCockpitView {
    pub fn new(state: CockpitState) -> Self {
        Self { state }
    }

    fn spawn_daemon_task<T, F, Fut, OnResult>(cx: &mut Context<Self>, work: F, on_result: OnResult)
    where
        T: Send + 'static,
        F: FnOnce(BarqDaemonClient) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T, String>> + Send + 'static,
        OnResult: FnOnce(&mut Self, Result<T, String>) + 'static,
    {
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let client = BarqDaemonClient::discover();
                    if tokio::runtime::Handle::try_current().is_ok() {
                        work(client).await
                    } else {
                        match tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            Ok(runtime) => runtime.block_on(work(client)),
                            Err(error) => Err(format!("failed to build tokio runtime: {error}")),
                        }
                    }
                })
                .await;

            if let Err(error) = this.update(cx, |view, cx| {
                on_result(view, result);
                cx.notify();
            }) {
                eprintln!("barq_ui: failed to update cockpit view from daemon task: {error:#}");
            }
        })
        .detach();
    }

    fn spawn_daemon_sync<T, F, Fut>(cx: &mut Context<Self>, success_status: String, work: F)
    where
        T: Send + 'static,
        F: FnOnce(BarqDaemonClient) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T, String>> + Send + 'static,
    {
        Self::spawn_daemon_task(cx, work, move |view, result| match result {
            Ok(_) => {
                view.state.last_refresh_status = Some(success_status);
            }
            Err(err) => {
                view.state.last_refresh_status = Some(format!("sync error: {err}"));
            }
        });
    }

    fn run_forge_doctor(&mut self, cx: &mut Context<Self>) {
        let repo_root = self
            .state
            .forge_onboarding
            .as_ref()
            .map(|card| card.repo_root.clone())
            .or_else(|| self.state.repo_root.clone())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));

        self.state.last_refresh_status = Some("running ForgeKit doctor...".to_string());
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let work = async {
                        let client =
                            barq_forge::ForgeClient::discover().map_err(|err| err.to_string())?;
                        client
                            .doctor(&repo_root)
                            .await
                            .map_err(|err| err.to_string())
                    };
                    if tokio::runtime::Handle::try_current().is_ok() {
                        work.await
                    } else {
                        match tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            Ok(runtime) => runtime.block_on(work),
                            Err(error) => Err(format!("failed to build tokio runtime: {error}")),
                        }
                    }
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                match result {
                    Ok(report) => {
                        let ok_count = report
                            .results
                            .iter()
                            .filter(|item| {
                                item.status.eq_ignore_ascii_case("ok")
                                    || item.status.eq_ignore_ascii_case("pass")
                            })
                            .count();
                        let total = report.results.len();
                        let summary = format!("{ok_count}/{total} checks passed");
                        let card = view
                            .state
                            .forge_onboarding
                            .get_or_insert_with(ForgeOnboardingCardState::default);
                        card.forgekit_version = report.forgekit_version;
                        card.node_version = report.node_version;
                        card.overall_ok = Some(report.overall_ok);
                        card.doctor_summary = Some(summary.clone());
                        view.state.last_refresh_status = Some(format!("doctor: {summary}"));
                    }
                    Err(err) => {
                        view.state.last_refresh_status = Some(format!("refresh error: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_forge_verify(&mut self, cx: &mut Context<Self>) {
        let repo_root = self
            .state
            .forge_onboarding
            .as_ref()
            .map(|card| card.repo_root.clone())
            .or_else(|| self.state.repo_root.clone())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));

        self.state.last_refresh_status = Some("running ForgeKit verify...".to_string());
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let work = async {
                        let client =
                            barq_forge::ForgeClient::discover().map_err(|err| err.to_string())?;
                        client
                            .verify(&repo_root, None)
                            .await
                            .map_err(|err| err.to_string())
                    };
                    if tokio::runtime::Handle::try_current().is_ok() {
                        work.await
                    } else {
                        match tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            Ok(runtime) => runtime.block_on(work),
                            Err(error) => Err(format!("failed to build tokio runtime: {error}")),
                        }
                    }
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                match result {
                    Ok(value) => {
                        let verdict = value
                            .get("verdict")
                            .and_then(|v| v.as_str())
                            .unwrap_or("completed");
                        view.state.last_refresh_status = Some(format!("verify: {verdict}"));
                    }
                    Err(err) => {
                        view.state.last_refresh_status = Some(format!("refresh error: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_guard_sweep(&mut self, cx: &mut Context<Self>) {
        let repo_root = self
            .state
            .forge_onboarding
            .as_ref()
            .map(|card| card.repo_root.clone())
            .or_else(|| self.state.repo_root.clone())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));

        let results = barq_forge::run_local_guard_sweep(&repo_root, &[], &self.state.guard_policy);
        let badges: Vec<GuardStatusBadge> = results
            .into_iter()
            .map(|result| GuardStatusBadge {
                guard: result.guard.as_str().to_string(),
                verdict: result.verdict.label().to_string(),
                detail: result.detail,
            })
            .collect();
        let count = badges.len();
        self.state.guard_results = badges;
        self.state.last_refresh_status = Some(format!("guard sweep: {count} checks completed"));
        cx.notify();
    }

    fn initialize_forgekit(&mut self, cx: &mut Context<Self>) {
        let Some(repo_root) = self
            .state
            .forge_onboarding
            .as_ref()
            .map(|card| card.repo_root.clone())
            .or_else(|| self.state.repo_root.clone())
        else {
            return;
        };

        if let Some(card) = &mut self.state.forge_onboarding {
            card.status_note = Some("Initializing ForgeKit and running sync...".to_string());
            cx.notify();
        }

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let run_onboarding = async {
                        let client =
                            barq_forge::ForgeClient::discover().map_err(|err| err.to_string())?;
                        barq_forge::apply_consented_onboarding(&client, &repo_root)
                            .await
                            .map_err(|err| err.to_string())
                    };
                    if tokio::runtime::Handle::try_current().is_ok() {
                        run_onboarding.await
                    } else {
                        match tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            Ok(runtime) => runtime.block_on(run_onboarding),
                            Err(error) => Err(format!("failed to build tokio runtime: {error}")),
                        }
                    }
                })
                .await;

            if let Err(error) = this.update(cx, |view, cx| {
                match result {
                    Ok(status) => {
                        view.state.apply_forge_onboarding(&status);
                        if let Some(card) = &mut view.state.forge_onboarding {
                            card.status_note =
                                Some("ForgeKit initialized and synced (.forge/).".to_string());
                        }
                    }
                    Err(error) => {
                        if let Some(card) = &mut view.state.forge_onboarding {
                            card.status_note = Some(format!("ForgeKit init failed: {error}"));
                        }
                    }
                }
                cx.notify();
            }) {
                eprintln!("barq_ui: failed to update cockpit view after ForgeKit init: {error:#}");
            }
        })
        .detach();
    }

    fn mutate_worktree_and_sync(
        &mut self,
        task_id: String,
        is_merge: bool,
        cx: &mut Context<Self>,
    ) {
        let applied = if is_merge {
            self.state.merge_worktree_with_feedback(&task_id)
        } else {
            self.state.discard_worktree(&task_id)
        };
        if applied && let Some(repo_root) = self.state.repo_root.clone() {
            let status = if is_merge {
                format!("merged {task_id}")
            } else {
                format!("discarded {task_id}")
            };
            Self::spawn_daemon_sync(cx, status, move |client| async move {
                if is_merge {
                    client.merge_worktree(&repo_root, &task_id).await
                } else {
                    client.discard_worktree(&repo_root, &task_id).await
                }
            });
        }
        cx.notify();
    }

    fn resolve_conflict_and_sync(
        &mut self,
        claim_key: String,
        resolution: ConflictResolution,
        mode: &'static str,
        winning_value: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.state.resolve_conflict(&claim_key, resolution)
            && let Some(repo_root) = self.state.repo_root.clone()
        {
            let status = format!("resolved {claim_key} ({mode})");
            Self::spawn_daemon_sync(cx, status, move |client| async move {
                client
                    .resolve_conflict(&repo_root, &claim_key, mode, winning_value.as_deref())
                    .await
            });
        }
        cx.notify();
    }
}

fn render_budget_progress_bar(label: &str, spent: f64, limit: f64) -> gpui::Div {
    let ratio = budget_utilization_ratio(spent, limit);
    let track_width = 180.0_f32;
    let fill_width = (ratio as f32) * track_width;
    let fill_color = if ratio >= 0.9 {
        rgb(0xf85149)
    } else if ratio >= 0.7 {
        rgb(0xd29922)
    } else {
        rgb(0x2ea043)
    };

    div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(format!("{label}: {:.0}%", ratio * 100.0))
        .child(
            div()
                .w(px(track_width))
                .h(px(6.0))
                .rounded(px(3.0))
                .bg(rgb(0x30363d))
                .child(
                    div()
                        .w(px(fill_width))
                        .h(px(6.0))
                        .rounded(px(3.0))
                        .bg(fill_color),
                ),
        )
}

impl Render for BarqCockpitView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pause_resume_label = if self.state.control.state == AgentRunState::Running {
            "Pause"
        } else {
            "Resume"
        };

        let mut root = div()
            .id("cockpit-scroll")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .bg(rgb(0x16181d))
            .text_color(rgb(0xe6edf3))
            .on_action(cx.listener(|this, _: &PauseActiveAgent, _window, cx| {
                this.state.control.pause();
                this.state.last_control_error = None;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &StopActiveAgent, _window, cx| {
                this.state.control.stop_by_user();
                this.state.last_control_error = None;
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child("⚡ Barq Cockpit (Mizan + ForgeKit)")
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(format!("{:?}", self.state.control.state))
                            .child(
                                div()
                                    .id("cockpit-refresh")
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0x1f6feb))
                                    .text_color(rgb(0xffffff))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        let repo_root = this
                                            .state
                                            .repo_root
                                            .clone()
                                            .or_else(|| std::env::current_dir().ok())
                                            .unwrap_or_else(|| PathBuf::from("."));
                                        let caps = crate::cockpit_state(cx).budget_caps;
                                        Self::spawn_daemon_task(
                                            cx,
                                            move |client| async move {
                                                client.fetch_cockpit_snapshot(&repo_root, caps).await
                                            },
                                            |view, fetched| match fetched {
                                                Ok(snapshot) => {
                                                    view.state.apply_daemon_snapshot(snapshot);
                                                    view.state.last_refresh_status =
                                                        Some("refreshed".to_string());
                                                }
                                                Err(err) => {
                                                    view.state.last_refresh_status =
                                                        Some(format!("refresh error: {err}"));
                                                }
                                            },
                                        );
                                    }))
                                    .child("Refresh"),
                            )
                            .child(
                                div()
                                    .id("cockpit-pause-resume")
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0x21262d))
                                    .text_color(rgb(0xe6edf3))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        if this.state.control.state == AgentRunState::Running {
                                            this.state.control.pause();
                                            this.state.last_control_error = None;
                                        } else {
                                            match this.state.control.resume() {
                                                Ok(()) => {
                                                    this.state.last_control_error = None;
                                                }
                                                Err(reason) => {
                                                    this.state.last_control_error =
                                                        Some(reason.to_string());
                                                }
                                            }
                                        }
                                        cx.notify();
                                    }))
                                    .child(pause_resume_label),
                            )
                            .child(
                                div()
                                    .id("cockpit-stop")
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0xf85149))
                                    .text_color(rgb(0xffffff))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.state.control.stop_by_user();
                                        this.state.last_control_error = None;
                                        cx.notify();
                                    }))
                                    .child("Stop"),
                            ),
                    ),
            )
            .child(format!(
                "Spend: ${:.4} / ${:.2} | Daily: ${:.4} / ${:.2} | Cache Hit: {:.1}% | Thinking Tokens: {}",
                self.state.meter.task_spent_usd,
                self.state.meter.per_task_limit_usd,
                self.state.meter.daily_spent_usd,
                self.state.meter.daily_limit_usd,
                self.state.meter.cache_hit_ratio * 100.0,
                self.state.meter.thinking_tokens
            ))
            .child(
                div()
                    .text_color(rgb(0x8b949e))
                    .child(format!(
                        "Pre-Run Est: ${:.4}–${:.4} | Hard Cap Enforcement: STOP before dispatch (no surprise overage)",
                        self.state.pre_run_estimate_min_usd,
                        self.state.pre_run_estimate_max_usd
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(16.0))
                    .child(render_budget_progress_bar(
                        "Task Budget",
                        self.state.meter.task_spent_usd,
                        self.state.meter.per_task_limit_usd,
                    ))
                    .child(render_budget_progress_bar(
                        "Daily Budget",
                        self.state.meter.daily_spent_usd,
                        self.state.meter.daily_limit_usd,
                    )),
            )
            .child(format!("Disclosure: {}", self.state.control.ai_disclosure))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .p(px(8.0))
                    .rounded(px(6.0))
                    .bg(rgb(0x1b1f27))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_color(rgb(0x14b8a6))
                                            .child(format!(
                                                "Mizan AI: {} (mode: {}, last model: {})",
                                                self.state.mizan_server_url,
                                                self.state.mizan_mode,
                                                self.state
                                                    .mizan_model
                                                    .as_deref()
                                                    .unwrap_or("none yet")
                                            )),
                                    )
                                    .child(div().text_color(rgb(0x8b949e)).child(format!(
                                        "Keychain (barq / mizan_api_key): {}",
                                        self.state
                                            .keychain_status
                                            .as_deref()
                                            .unwrap_or("not checked yet")
                                    )))
                                    .when_some(
                                        self.state.mizan_health_status.clone(),
                                        |el, status| {
                                            el.child(
                                                div()
                                                    .text_color(rgb(0xc9d1d9))
                                                    .child(format!("Probe: {status}")),
                                            )
                                        },
                                    ),
                            )
                            .child(
                                div()
                                    .id("cockpit-check-mizan-keychain")
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0x0f3d39))
                                    .text_color(rgb(0x14b8a6))
                                    .cursor_pointer()
                                    .child("Test Daemon & Keychain")
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.state.mizan_health_status =
                                            Some("probing barq-daemon...".to_string());
                                        cx.notify();
                                        Self::spawn_daemon_task(
                                            cx,
                                            |client| async move {
                                                client.fetch_keychain_check().await
                                            },
                                            |view, result| match result {
                                                Ok(payload) => {
                                                    let available = payload
                                                        .get("available")
                                                        .and_then(|v| v.as_bool())
                                                        .unwrap_or(false);
                                                    let detail = payload
                                                        .get("detail")
                                                        .and_then(|v| v.as_str())
                                                        .unwrap_or("read-only probe complete");
                                                    view.state.keychain_status = Some(if available {
                                                        "Available (read-only verified)".to_string()
                                                    } else {
                                                        format!("Unavailable ({detail})")
                                                    });
                                                    view.state.mizan_health_status = Some(if available {
                                                        "Daemon & Keychain ready".to_string()
                                                    } else {
                                                        format!("Check needed: {detail}")
                                                    });
                                                }
                                                Err(err) => {
                                                    view.state.keychain_status =
                                                        Some("Probe error".to_string());
                                                    view.state.mizan_health_status =
                                                        Some(format!("Error: {err}"));
                                                }
                                            },
                                        );
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id("cockpit-quick-doctor")
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0x21262d))
                                    .text_color(rgb(0xe6edf3))
                                    .cursor_pointer()
                                    .child("Run Doctor")
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.run_forge_doctor(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("cockpit-quick-verify")
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0x21262d))
                                    .text_color(rgb(0xe6edf3))
                                    .cursor_pointer()
                                    .child("Run Verify")
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.run_forge_verify(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("cockpit-quick-guards")
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0x21262d))
                                    .text_color(rgb(0xe6edf3))
                                    .cursor_pointer()
                                    .child("Guard Sweep")
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.run_guard_sweep(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("cockpit-quick-sdd")
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0x1f6feb))
                                    .text_color(rgb(0xffffff))
                                    .cursor_pointer()
                                    .child("SDD Spec Pane")
                                    .on_click(|_event, _window, cx| {
                                        crate::open_sdd_window(cx);
                                    }),
                            ),
                    ),
            );

        if let Some(error) = &self.state.last_control_error {
            root = root.child(
                div()
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(4.0))
                    .bg(rgb(0x3d1c1e))
                    .text_color(rgb(0xf85149))
                    .child(format!("Control notice: {error}")),
            );
        }

        if let Some(status) = &self.state.last_refresh_status {
            let is_error =
                status.starts_with("refresh error:") || status.starts_with("sync error:");
            root = root.child(
                div()
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(4.0))
                    .bg(if is_error {
                        rgb(0x3d1c1e)
                    } else {
                        rgb(0x162b1f)
                    })
                    .text_color(if is_error {
                        rgb(0xf85149)
                    } else {
                        rgb(0x3fb950)
                    })
                    .child(format!("Daemon status: {status}")),
            );
        }

        if let Some(attestation) = &self.state.mizan_attestation
            && !attestation.is_empty()
        {
            let mut row = div().flex().flex_row().items_center().gap(px(8.0));
            if let Some(receipt) = &attestation.sakk_receipt {
                let status_label = receipt
                    .status
                    .as_deref()
                    .or(match receipt.verified {
                        Some(true) => Some("verified"),
                        Some(false) => Some("unverified"),
                        None => None,
                    })
                    .unwrap_or("recorded");
                let hash_suffix = receipt
                    .sha256
                    .as_deref()
                    .map(|hash| {
                        let short = if hash.len() > 12 { &hash[..12] } else { hash };
                        format!(" sha256={short}")
                    })
                    .unwrap_or_default();
                row = row.child(
                    div()
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(4.0))
                        .bg(rgb(0x162b1f))
                        .text_color(rgb(0x3fb950))
                        .child(format!(
                            "Sakk Receipt: {} ({status_label}{hash_suffix})",
                            receipt.receipt_id
                        )),
                );
            }
            if let Some(grade) = &attestation.isnad_grade {
                row = row.child(
                    div()
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(4.0))
                        .bg(rgb(0x1b2b3a))
                        .text_color(rgb(0x58a6ff))
                        .child(format!("Isnad: {grade}")),
                );
            }
            root = root.child(row);
        }

        // Mizan workflow pipeline strip + Dhikr memory status badge.
        {
            const STAGES: [(&str, &str); 8] = [
                ("task", "Task"),
                ("fahm", "Fahm"),
                ("tadbir", "Tadbir"),
                ("izn", "Izn"),
                ("guards", "Guards"),
                ("sandbox", "Sandbox"),
                ("sidq", "Sidq"),
                ("sakk", "Sakk"),
            ];
            let latest_stage = self
                .state
                .workflow_steps
                .last()
                .map(|step| step.stage.to_ascii_lowercase());
            let mut pipeline_row = div().flex().flex_wrap().items_center().gap(px(4.0));
            for (index, (stage_key, label)) in STAGES.iter().enumerate() {
                if index > 0 {
                    pipeline_row = pipeline_row.child(div().text_color(rgb(0x484f58)).child("→"));
                }
                let observed = self
                    .state
                    .workflow_steps
                    .iter()
                    .any(|step| step.stage.eq_ignore_ascii_case(stage_key));
                let is_active = latest_stage.as_deref() == Some(*stage_key);
                let (bg_hex, fg_hex) = if is_active {
                    (0xf59e0b, 0x111827)
                } else if observed {
                    (0x0f3d39, 0x14b8a6)
                } else {
                    (0x1f242c, 0x8b949e)
                };
                pipeline_row = pipeline_row.child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(rgb(bg_hex))
                        .text_color(rgb(fg_hex))
                        .child(*label),
                );
            }

            let dhikr_badge = if self.state.dhikr_memory_enabled {
                div()
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(rgb(0x0f3d39))
                    .text_color(rgb(0x14b8a6))
                    .child("Dhikr Memory: Active")
            } else {
                div()
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(rgb(0x21262d))
                    .text_color(rgb(0x8b949e))
                    .child("Dhikr Memory: Off")
            };

            let mut workflow_box = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(rgb(0x1b1f27))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(pipeline_row)
                        .child(dhikr_badge),
                );

            let recent_start = self.state.workflow_steps.len().saturating_sub(4);
            for step in &self.state.workflow_steps[recent_start..] {
                let detail_suffix = step
                    .detail
                    .as_deref()
                    .map(|detail| format!(" — {detail}"))
                    .unwrap_or_default();
                workflow_box = workflow_box.child(div().text_color(rgb(0x8b949e)).child(format!(
                    "[{}] {} ({}){}",
                    title_case_stage(&step.stage),
                    step.label,
                    step.status,
                    detail_suffix
                )));
            }

            root = root.child(workflow_box);
        }

        if let Some(forge_card) = &self.state.forge_onboarding {
            let forgekit_label = match forge_card
                .forgekit_version
                .clone()
                .or_else(barq_forge::bundled_forgekit_version)
            {
                Some(version) => format!("ForgeKit v{version}"),
                None => "ForgeKit (version unknown)".to_string(),
            };
            let node_text = forge_card
                .node_version
                .as_deref()
                .unwrap_or("Node >=22 managed/system");
            let doctor_text = match (forge_card.overall_ok, &forge_card.doctor_summary) {
                (Some(true), Some(summary)) => format!("Doctor OK — {summary}"),
                (Some(false), Some(summary)) => format!("Doctor ISSUES — {summary}"),
                (_, Some(summary)) => summary.clone(),
                _ => "Doctor pending".to_string(),
            };
            let cortex_text = if forge_card.cortex_pinned {
                format!(
                    "Cortex MCP: Pinned ({} tools)",
                    forge_card.cortex_tools_count
                )
            } else {
                "Cortex MCP: Registered (forge-cortex)".to_string()
            };

            let mut forge_box = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(rgb(0x1f242c))
                .child(format!("{forgekit_label} | {node_text} | {cortex_text}"))
                .child(doctor_text);

            for warning in &forge_card.shadow_warnings {
                forge_box = forge_box.child(
                    div()
                        .px(px(6.0))
                        .py(px(3.0))
                        .rounded(px(4.0))
                        .bg(rgb(0x3a2c14))
                        .text_color(rgb(0xd29922))
                        .child(format!("Instruction precedence notice: {warning}")),
                );
            }

            if let Some(note) = &forge_card.status_note {
                forge_box = forge_box.child(div().text_color(rgb(0x8b949e)).child(note.clone()));
            }

            if let Some(catalog) = &self.state.forge_catalog {
                forge_box = forge_box.child(div().text_color(rgb(0x14b8a6)).child(format!(
                    "Skills: {} | Crew: {} | Guards: {} | Commands: {}",
                    catalog.skills_count,
                    catalog.crew_count,
                    catalog.guards_count,
                    catalog.commands_count
                )));
            }

            for guard in &self.state.guard_results {
                let (bg_hex, fg_hex) = if guard.verdict.eq_ignore_ascii_case("block") {
                    (0x3d1c1e, 0xf85149)
                } else if guard.verdict.eq_ignore_ascii_case("warn") {
                    (0x3a2c14, 0xf59e0b)
                } else {
                    (0x0f3d39, 0x14b8a6)
                };
                forge_box = forge_box.child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(rgb(bg_hex))
                        .text_color(rgb(fg_hex))
                        .child(format!(
                            "Guard [{}] {}: {}",
                            guard.guard, guard.verdict, guard.detail
                        )),
                );
            }

            if forge_card.consent_pending && !forge_card.consent_dismissed {
                forge_box = forge_box
                    .child(
                        div()
                            .text_color(rgb(0xc9d1d9))
                            .child(format!(
                                "No .forge/ directory detected in '{}'. Barq has NOT written any files. Initialize ForgeKit here?",
                                forge_card.repo_root.display()
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("barq-forge-init-consent")
                                    .px(px(10.0))
                                    .py(px(4.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0x238636))
                                    .text_color(rgb(0xffffff))
                                    .cursor_pointer()
                                    .child("Initialize ForgeKit")
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.initialize_forgekit(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("barq-forge-dismiss-consent")
                                    .px(px(10.0))
                                    .py(px(4.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0x30363d))
                                    .text_color(rgb(0xc9d1d9))
                                    .cursor_pointer()
                                    .child("Dismiss")
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.state.dismiss_forge_onboarding();
                                        cx.notify();
                                    })),
                            ),
                    );
            }

            root = root.child(forge_box);
        } else if self.state.forge_catalog.is_some() || !self.state.guard_results.is_empty() {
            let mut standalone = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(rgb(0x1f242c))
                .child("ForgeKit Bundled Engine");
            if let Some(catalog) = &self.state.forge_catalog {
                standalone = standalone.child(div().text_color(rgb(0x14b8a6)).child(format!(
                    "Skills: {} | Crew: {} | Guards: {} | Commands: {}",
                    catalog.skills_count,
                    catalog.crew_count,
                    catalog.guards_count,
                    catalog.commands_count
                )));
            }
            for guard in &self.state.guard_results {
                let (bg_hex, fg_hex) = if guard.verdict.eq_ignore_ascii_case("block") {
                    (0x3d1c1e, 0xf85149)
                } else if guard.verdict.eq_ignore_ascii_case("warn") {
                    (0x3a2c14, 0xf59e0b)
                } else {
                    (0x0f3d39, 0x14b8a6)
                };
                standalone = standalone.child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(rgb(bg_hex))
                        .text_color(rgb(fg_hex))
                        .child(format!(
                            "Guard [{}] {}: {}",
                            guard.guard, guard.verdict, guard.detail
                        )),
                );
            }
            root = root.child(standalone);
        }

        if let Some(session) = &self.state.persisted_session {
            let goal = session.active_goal.as_deref().unwrap_or("(no active goal)");
            let cp = session.last_checkpoint_id.as_deref().unwrap_or("none");
            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .p(px(8.0))
                    .rounded(px(6.0))
                    .bg(rgb(0x182524))
                    .text_color(rgb(0x14b8a6))
                    .child(format!(
                        "Session Resume Ready: {} (mode: {}, last checkpoint: {})",
                        session.session_id, session.mode, cp
                    ))
                    .child(
                        div()
                            .text_color(rgb(0xc9d1d9))
                            .child(format!("Goal: {goal}")),
                    ),
            );
        }

        if !self.state.checkpoints.is_empty() {
            let mut cp_box = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(rgb(0x1f242c))
                .child("Checkpoints & One-Click Rollback")
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(3.0))
                        .rounded(px(4.0))
                        .bg(rgb(0x3a2c14))
                        .text_color(rgb(0xd29922))
                        .child("Rollback restores workspace files & Git tree only — does not undo external shell, database, or network side-effects."),
                );
            for (idx, cp) in self.state.checkpoints.iter().enumerate() {
                let thread_for_files = cp.thread_id.clone();
                let id_for_files = cp.id.clone();
                let thread_for_thread = cp.thread_id.clone();
                let id_for_thread = cp.id.clone();
                let repo_files = self.state.repo_root.clone();
                let repo_thread = self.state.repo_root.clone();
                cp_box = cp_box.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(format!(
                            "{} [{}] {} ({})",
                            cp.id, cp.branch_id, cp.label, cp.sha256_short
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id(("cockpit-cp-rollback-files", idx))
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .bg(rgb(0x1f6feb))
                                        .text_color(rgb(0xffffff))
                                        .cursor_pointer()
                                        .child("Rollback Files")
                                        .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                            let root_path = repo_files
                                                .clone()
                                                .or_else(|| std::env::current_dir().ok())
                                                .unwrap_or_else(|| PathBuf::from("."));
                                            let tid = thread_for_files.clone();
                                            let cid = id_for_files.clone();
                                            Self::spawn_daemon_sync(
                                                cx,
                                                format!("rolled back files to {cid}"),
                                                move |client| async move {
                                                    client
                                                        .rewind_checkpoint(
                                                            &root_path, &tid, &cid, true,
                                                        )
                                                        .await
                                                },
                                            );
                                        })),
                                )
                                .child(
                                    div()
                                        .id(("cockpit-cp-rollback-thread", idx))
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .bg(rgb(0x30363d))
                                        .text_color(rgb(0xe6edf3))
                                        .cursor_pointer()
                                        .child("Thread Only")
                                        .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                            let root_path = repo_thread
                                                .clone()
                                                .or_else(|| std::env::current_dir().ok())
                                                .unwrap_or_else(|| PathBuf::from("."));
                                            let tid = thread_for_thread.clone();
                                            let cid = id_for_thread.clone();
                                            Self::spawn_daemon_sync(
                                                cx,
                                                format!("branched thread at {cid}"),
                                                move |client| async move {
                                                    client
                                                        .rewind_checkpoint(
                                                            &root_path, &tid, &cid, false,
                                                        )
                                                        .await
                                                },
                                            );
                                        })),
                                ),
                        ),
                );
            }
            root = root.child(cp_box);
        }

        let sorted_worktrees = self.state.sorted_worktrees_by_risk();
        let manual_review_count = sorted_worktrees
            .iter()
            .filter(|(tier, _)| tier.requires_manual_review())
            .count();
        let low_risk_count = sorted_worktrees.len().saturating_sub(manual_review_count);
        if !sorted_worktrees.is_empty() {
            root = root.child(div().text_color(rgb(0xc9d1d9)).child(format!(
                "Diff Review Queue (Risk-Sorted): Needs Manual Review ({manual_review_count}) | Verified Low-Risk ({low_risk_count})"
            )));
        }

        let mut shown_low_header = false;
        for (idx, (risk_tier, card)) in sorted_worktrees.into_iter().enumerate() {
            if !risk_tier.requires_manual_review() && !shown_low_header {
                shown_low_header = true;
                root = root.child(
                    div()
                        .text_color(rgb(0x14b8a6))
                        .child(format!("Verified Low-Risk ({low_risk_count})")),
                );
            }
            let (risk_bg, risk_fg) = risk_tier.badge_colors();
            let verdict = BadgeVerifyVerdict::from_str_lossy(&card.verify_verdict);
            let badge = GovernanceBadgeView::new(verdict, card.lean_warning, None);
            let task_id_for_merge = card.task_id.clone();
            let task_id_for_discard = card.task_id.clone();

            let mut card_element = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(rgb(0x1f242c))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .bg(rgb(risk_bg))
                                        .text_color(rgb(risk_fg))
                                        .child(risk_tier.label()),
                                )
                                .child(format!(
                                    "Worktree {} [{}] port={} state={:?} ({} files)",
                                    card.task_id,
                                    card.branch_name,
                                    card.port,
                                    card.action_state,
                                    card.changed_files.len()
                                )),
                        )
                        .child(badge),
                );

            if !card.changed_files.is_empty() {
                let mut files_list = div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .pl(px(8.0))
                    .text_color(rgb(0x8b949e));
                for file_path in card.changed_files.iter().take(5) {
                    files_list = files_list.child(format!("• {file_path}"));
                }
                if card.changed_files.len() > 5 {
                    files_list =
                        files_list.child(format!("+{} more", card.changed_files.len() - 5));
                }
                card_element = card_element.child(files_list);
            }

            root = root.child(
                card_element.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id(("cockpit-wt-merge", idx))
                                .px(px(8.0))
                                .py(px(4.0))
                                .rounded(px(4.0))
                                .bg(rgb(0x2ea043))
                                .text_color(rgb(0xffffff))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.mutate_worktree_and_sync(
                                        task_id_for_merge.clone(),
                                        true,
                                        cx,
                                    );
                                }))
                                .child("Merge"),
                        )
                        .child(
                            div()
                                .id(("cockpit-wt-discard", idx))
                                .px(px(8.0))
                                .py(px(4.0))
                                .rounded(px(4.0))
                                .bg(rgb(0x30363d))
                                .text_color(rgb(0xe6edf3))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.mutate_worktree_and_sync(
                                        task_id_for_discard.clone(),
                                        false,
                                        cx,
                                    );
                                }))
                                .child("Discard"),
                        ),
                ),
            );
        }

        for (idx, conflict) in self.state.conflicts.iter().enumerate() {
            let claim_key_approve = conflict.claim_key.clone();
            let claim_key_supersede = conflict.claim_key.clone();
            let claim_key_purge = conflict.claim_key.clone();
            let primary_value = conflict.competing_values.keys().next().cloned();
            let supersede_value = conflict.competing_values.keys().next_back().cloned();

            let mut conflict_card = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(rgb(0x1f242c))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(format!(
                            "Hikmah Conflict [{}] ({} values) -> {:?}",
                            conflict.claim_key,
                            conflict.competing_values.len(),
                            conflict.resolution
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id(("cockpit-conflict-approve", idx))
                                        .px(px(8.0))
                                        .py(px(4.0))
                                        .rounded(px(4.0))
                                        .bg(rgb(0x2ea043))
                                        .text_color(rgb(0xffffff))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _event, _window, cx| {
                                            if let Some(value) = primary_value.clone() {
                                                this.resolve_conflict_and_sync(
                                                    claim_key_approve.clone(),
                                                    ConflictResolution::AcceptValue {
                                                        value: value.clone(),
                                                    },
                                                    "approve",
                                                    Some(value),
                                                    cx,
                                                );
                                            }
                                        }))
                                        .child("Approve"),
                                )
                                .child(
                                    div()
                                        .id(("cockpit-conflict-supersede", idx))
                                        .px(px(8.0))
                                        .py(px(4.0))
                                        .rounded(px(4.0))
                                        .bg(rgb(0x1f6feb))
                                        .text_color(rgb(0xffffff))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _event, _window, cx| {
                                            if let Some(value) = supersede_value.clone() {
                                                this.resolve_conflict_and_sync(
                                                    claim_key_supersede.clone(),
                                                    ConflictResolution::AcceptValue {
                                                        value: value.clone(),
                                                    },
                                                    "supersede",
                                                    Some(value),
                                                    cx,
                                                );
                                            }
                                        }))
                                        .child("Supersede"),
                                )
                                .child(
                                    div()
                                        .id(("cockpit-conflict-purge", idx))
                                        .px(px(8.0))
                                        .py(px(4.0))
                                        .rounded(px(4.0))
                                        .bg(rgb(0xf85149))
                                        .text_color(rgb(0xffffff))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _event, _window, cx| {
                                            this.resolve_conflict_and_sync(
                                                claim_key_purge.clone(),
                                                ConflictResolution::PurgeAll,
                                                "purge",
                                                None,
                                                cx,
                                            );
                                        }))
                                        .child("Purge"),
                                ),
                        ),
                );

            if !conflict.competing_values.is_empty() {
                let mut values_row = div().flex().flex_wrap().items_start().gap(px(8.0));
                for (value, trace_ids) in &conflict.competing_values {
                    let traces_label = if trace_ids.is_empty() {
                        "none".to_string()
                    } else {
                        trace_ids.join(", ")
                    };
                    values_row = values_row.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .p(px(6.0))
                            .rounded(px(4.0))
                            .bg(rgb(0x16181d))
                            .child(format!("Value: {value}"))
                            .child(
                                div()
                                    .text_color(rgb(0x8b949e))
                                    .child(format!("Traces: {traces_label}")),
                            ),
                    );
                }
                conflict_card = conflict_card.child(values_row);
            }

            root = root.child(conflict_card);
        }

        let preset_steers = [
            ("Focus scope", "Keep changes strictly within target crate"),
            ("Run tests", "Run targeted unit tests before continuing"),
            ("Summarize", "Pause edits and summarize current findings"),
        ];
        let mut preset_row = div().flex().flex_wrap().items_center().gap(px(6.0));
        for (preset_index, (label, instruction)) in preset_steers.iter().enumerate() {
            let preset_instruction = (*instruction).to_string();
            preset_row = preset_row.child(
                div()
                    .id(("cockpit-steer-preset", preset_index))
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(4.0))
                    .bg(rgb(0x21262d))
                    .text_color(rgb(0xe6edf3))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.state.steer_draft = preset_instruction.clone();
                        cx.notify();
                    }))
                    .child(*label),
            );
        }

        let draft_display = if self.state.steer_draft.trim().is_empty() {
            "<no steer draft>".to_string()
        } else {
            self.state.steer_draft.clone()
        };

        let mut steer_section = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(6.0))
            .bg(rgb(0x1f242c))
            .child("Operator Steer")
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .p(px(6.0))
                            .rounded(px(4.0))
                            .bg(rgb(0x16181d))
                            .text_color(if self.state.steer_draft.trim().is_empty() {
                                rgb(0x8b949e)
                            } else {
                                rgb(0xe6edf3)
                            })
                            .child(format!("Draft: {draft_display}")),
                    )
                    .child(
                        div()
                            .id("cockpit-send-steer")
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(4.0))
                            .bg(rgb(0x1f6feb))
                            .text_color(rgb(0xffffff))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                if let Some(instruction) = this.state.submit_steer_draft()
                                    && let Some(repo_root) = this.state.repo_root.clone()
                                {
                                    let status = format!("steer sent: {instruction}");
                                    Self::spawn_daemon_sync(cx, status, move |client| async move {
                                        client.send_steer(&repo_root, &instruction).await
                                    });
                                }
                                cx.notify();
                            }))
                            .child("Send Steer"),
                    ),
            )
            .child(preset_row);

        for steer in &self.state.pending_steers {
            steer_section = steer_section.child(format!("Steer queued: {steer}"));
        }

        root = root.child(steer_section);

        root
    }
}

fn title_case_stage(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "task" => "Task".to_string(),
        "fahm" => "Fahm".to_string(),
        "tadbir" => "Tadbir".to_string(),
        "izn" => "Izn".to_string(),
        "guards" => "Guards".to_string(),
        "sandbox" => "Sandbox".to_string(),
        "sidq" => "Sidq".to_string(),
        "sakk" => "Sakk".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => "Ready".to_string(),
            }
        }
    }
}
