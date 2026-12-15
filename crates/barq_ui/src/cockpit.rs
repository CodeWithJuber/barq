use crate::badges::{BadgeVerifyVerdict, GovernanceBadgeView};
use crate::daemon_client::BarqDaemonClient;
use crate::{PauseActiveAgent, StopActiveAgent};
use gpui::{
    AppContext as _, Context, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled, Window, div, px, rgb,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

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
    50.0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SpendCacheMeter {
    pub task_spent_usd: f64,
    pub per_task_limit_usd: f64,
    #[serde(default)]
    pub daily_spent_usd: f64,
    #[serde(default = "default_daily_limit_usd")]
    pub daily_limit_usd: f64,
    pub cache_hit_ratio: f64,
    pub thinking_tokens: u64,
}

impl Default for SpendCacheMeter {
    fn default() -> Self {
        Self {
            task_spent_usd: 0.0,
            per_task_limit_usd: 5.0,
            daily_spent_usd: 0.0,
            daily_limit_usd: default_daily_limit_usd(),
            cache_hit_ratio: 0.0,
            thinking_tokens: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CockpitDaemonSnapshot {
    pub task_spent_usd: f64,
    pub per_task_limit_usd: f64,
    pub daily_spent_usd: f64,
    pub daily_limit_usd: f64,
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
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CockpitState {
    pub meter: SpendCacheMeter,
    pub control: ExternalControlGate,
    pub worktrees: Vec<WorktreeCard>,
    pub conflicts: Vec<ConflictQueueItem>,
    pub pending_steers: Vec<String>,
    pub last_control_error: Option<String>,
    #[serde(default)]
    pub repo_root: Option<PathBuf>,
    #[serde(default)]
    pub last_refresh_status: Option<String>,
}

impl CockpitState {
    pub fn apply_daemon_snapshot(&mut self, snapshot: CockpitDaemonSnapshot) {
        self.meter.task_spent_usd = snapshot.task_spent_usd;
        self.meter.per_task_limit_usd = snapshot.per_task_limit_usd;
        self.meter.daily_spent_usd = snapshot.daily_spent_usd;
        self.meter.daily_limit_usd = snapshot.daily_limit_usd;
        self.meter.cache_hit_ratio = snapshot.cache_hit_ratio;
        self.meter.thinking_tokens = snapshot.thinking_tokens;
        self.worktrees = snapshot.worktrees;
        self.conflicts = snapshot.conflicts;
        self.pending_steers = snapshot.pending_steers;
        if let Some(control_state) = snapshot.control_state {
            self.control.state = control_state;
            self.last_control_error = None;
        }
    }

    pub fn apply_daemon_json(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let snapshot: CockpitDaemonSnapshot = serde_json::from_str(json)?;
        self.apply_daemon_snapshot(snapshot);
        Ok(())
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

    fn mutate_worktree_and_sync(
        &mut self,
        task_id: String,
        is_merge: bool,
        cx: &mut Context<Self>,
    ) {
        let applied = if is_merge {
            self.state.merge_worktree(&task_id)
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

impl Render for BarqCockpitView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pause_resume_label = if self.state.control.state == AgentRunState::Running {
            "Pause"
        } else {
            "Resume"
        };

        let mut root = div()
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
                    .child("Barq Cockpit (forge dash)")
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
                                        Self::spawn_daemon_task(
                                            cx,
                                            move |client| async move {
                                                client.fetch_cockpit_snapshot(&repo_root).await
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
            .child(format!("Disclosure: {}", self.state.control.ai_disclosure));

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

        for (idx, card) in self.state.worktrees.iter().enumerate() {
            let verdict = BadgeVerifyVerdict::from_str_lossy(&card.verify_verdict);
            let badge = GovernanceBadgeView::new(verdict, card.lean_warning, None);
            let task_id_for_merge = card.task_id.clone();
            let task_id_for_discard = card.task_id.clone();

            root = root.child(
                div()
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
                            .child(format!(
                                "Worktree {} [{}] port={} state={:?} ({} files)",
                                card.task_id,
                                card.branch_name,
                                card.port,
                                card.action_state,
                                card.changed_files.len()
                            ))
                            .child(badge),
                    )
                    .child(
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

            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .p(px(8.0))
                    .rounded(px(6.0))
                    .bg(rgb(0x1f242c))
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
        }

        for steer in &self.state.pending_steers {
            root = root.child(format!("Steer queued: {steer}"));
        }

        root
    }
}
