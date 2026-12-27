use gpui::{AppContext as _, BorrowAppContext as _};

pub mod badges;
pub mod cockpit;
pub mod daemon_client;
pub mod sdd;

pub use badges::{BadgeVerifyVerdict, GovernanceBadgeView};
pub use cockpit::{
    AgentRunState, BarqCockpitView, BarqStripSummary, CheckpointCard, CockpitDaemonSnapshot,
    CockpitState, ConflictQueueItem, ConflictResolution, ExternalControlGate, ForgeCatalogSummary,
    ForgeOnboardingCardState, GuardStatusBadge, MizanAttestationBadge, PersistedSessionSummary,
    SakkReceiptBadge, SpendCacheMeter, WorkflowStepBadge, WorktreeActionState, WorktreeCard,
    WorktreeRiskTier, budget_utilization_ratio, classify_worktree_risk,
};
pub use daemon_client::{BarqDaemonClient, block_on_daemon};
pub use sdd::{
    EarsRequirement, SddSpecDocument, SddSpecPaneView, SddTaskNode, SprintContractRole,
    TaskComplexity, WorkflowMode, select_workflow_mode,
};

gpui::actions!(
    barq_ui,
    [
        /// Toggle the Barq Cockpit (`forge dash`) panel.
        ToggleBarqCockpit,
        /// Toggle the Spec-Driven Development pane.
        ToggleSddPane,
        /// Pause the active Barq agent loop externally.
        PauseActiveAgent,
        /// Stop the active Barq agent loop externally.
        StopActiveAgent,
        /// Verify open diffs via `barq-daemon forge-verify` and attach governance badges.
        VerifyOpenDiffs,
        /// Run bundled ForgeKit doctor health diagnostics.
        ForgeDoctor,
        /// Run bundled ForgeKit verify on the active workspace.
        ForgeVerify,
        /// Run bundled ForgeKit preflight check on the active workspace.
        ForgePreflight,
        /// Run bundled ForgeKit substrate check on the active workspace.
        ForgeSubstrate,
        /// Run bundled ForgeKit impact check on the active workspace.
        ForgeImpact,
        /// Run Barq native ForgeKit guard sweep (secrets, protect-paths).
        ForgeGuardSweep,
        /// Inspect bundled ForgeKit skills, crew, guards, and commands catalog.
        ForgeSkillsCatalog,
    ]
);

/// Global UI state for Barq's Cockpit (`forge dash`) and Spec-Driven Development panes.
#[derive(Debug, Clone, Default)]
pub struct BarqUiGlobalState {
    pub cockpit_visible: bool,
    pub sdd_visible: bool,
    pub cockpit: CockpitState,
    pub active_sdd: Option<SddSpecDocument>,
    pub cockpit_window: Option<gpui::WindowHandle<BarqCockpitView>>,
    pub sdd_window: Option<gpui::WindowHandle<SddSpecPaneView>>,
}

impl gpui::Global for BarqUiGlobalState {}

impl BarqUiGlobalState {
    pub fn toggle_cockpit(&mut self) {
        self.cockpit_visible = !self.cockpit_visible;
    }

    pub fn toggle_sdd(&mut self) {
        self.sdd_visible = !self.sdd_visible;
    }

    pub fn pause_agent(&mut self) {
        self.cockpit.control.pause();
    }

    pub fn stop_agent(&mut self) {
        self.cockpit.control.stop_by_user();
    }
}

/// Returns a default EARS spec document when no feature spec is currently active.
pub fn default_sdd_document() -> SddSpecDocument {
    SddSpecDocument {
        feature_name: "Barq SDD Workspace".to_string(),
        active_role: SprintContractRole::Planner,
        requirements: vec![EarsRequirement {
            id: "REQ-1".to_string(),
            when_condition: "a multi-file task is opened in Barq".to_string(),
            system_shall: "enforce EARS requirements and parallel wave contracts".to_string(),
        }],
        non_goals: vec!["No unverified speculative edits outside scope".to_string()],
        design_interfaces: vec!["SddSpecPaneView::new".to_string()],
        tasks: vec![SddTaskNode {
            id: "T1".to_string(),
            title: "Define requirements, design interfaces, and task waves".to_string(),
            depends_on: Vec::new(),
            completed: false,
        }],
    }
}

fn default_sdd_complexity() -> TaskComplexity {
    TaskComplexity {
        files_touched: 3,
        touches_public_api: false,
        touches_schema_or_db: false,
        touches_auth_or_security: false,
    }
}

fn ensure_global_state(cx: &mut gpui::App) {
    if !cx.has_global::<BarqUiGlobalState>() {
        cx.set_global(BarqUiGlobalState::default());
    }
}

fn update_global_state(cx: &mut gpui::App, update: impl FnOnce(&mut BarqUiGlobalState)) {
    ensure_global_state(cx);
    cx.update_global::<BarqUiGlobalState, _>(|state, _cx| update(state));
}

fn barq_window_options(
    title: &'static str,
    width: f32,
    height: f32,
    cx: &gpui::App,
) -> gpui::WindowOptions {
    let display_id = cx.active_display().map(|display| display.id());
    let window_size = gpui::size(gpui::px(width), gpui::px(height));
    gpui::WindowOptions {
        titlebar: Some(gpui::TitlebarOptions {
            title: Some(title.into()),
            appears_transparent: false,
            traffic_light_position: None,
        }),
        window_bounds: Some(gpui::WindowBounds::centered(display_id, window_size, cx)),
        display_id,
        focus: true,
        show: true,
        ..Default::default()
    }
}

fn close_window_if_open<V: 'static + gpui::Render>(
    window: Option<gpui::WindowHandle<V>>,
    cx: &mut gpui::App,
) -> bool {
    let Some(handle) = window else {
        return false;
    };
    handle
        .update(cx, |_, window, _| {
            window.remove_window();
        })
        .is_ok()
}

/// Opens (or focuses if already open) the native GPUI Barq Cockpit window.
pub fn open_cockpit_window(cx: &mut gpui::App) {
    ensure_global_state(cx);
    let (existing_window, cockpit_state) = {
        let state = cx.global::<BarqUiGlobalState>();
        (state.cockpit_window, state.cockpit.clone())
    };

    if let Some(handle) = existing_window {
        let cockpit_state_for_update = cockpit_state.clone();
        if handle
            .update(cx, |view, window, cx| {
                view.state = cockpit_state_for_update;
                window.activate_window();
                cx.notify();
            })
            .is_ok()
        {
            update_global_state(cx, |state| {
                state.cockpit_visible = true;
            });
            return;
        }
        update_global_state(cx, |state| {
            state.cockpit_window = None;
        });
    }

    let options = barq_window_options("Barq Cockpit", 840.0, 640.0, cx);
    let open_task = cx.open_window(options, move |window, cx| {
        window.set_window_title("Barq Cockpit");
        cx.new(|cx| {
            // The window keeps its own copy of the state; the model changes while it is open.
            cx.observe_global::<BarqUiGlobalState>(|view: &mut BarqCockpitView, cx| {
                let model = &cx.global::<BarqUiGlobalState>().cockpit.mizan_model;
                if view.state.mizan_model != *model {
                    view.state.mizan_model = model.clone();
                    cx.notify();
                }
            })
            .detach();
            BarqCockpitView::new(cockpit_state)
        })
    });

    cx.spawn(async move |cx| match open_task.await {
        Ok(handle) => {
            cx.update(|cx| {
                update_global_state(cx, |state| {
                    state.cockpit_window = Some(handle);
                    state.cockpit_visible = true;
                });
            });
        }
        Err(error) => {
            eprintln!("barq_ui: failed to open Barq Cockpit window: {error:#}");
            cx.update(|cx| {
                update_global_state(cx, |state| {
                    state.cockpit_window = None;
                    state.cockpit_visible = false;
                });
            });
        }
    })
    .detach();
}

/// Updates global Cockpit state and any open Cockpit window with ForgeKit onboarding / doctor info.
pub fn update_cockpit_onboarding(cx: &mut gpui::App, status: &barq_forge::ForgeOnboardingStatus) {
    ensure_global_state(cx);
    let existing_window = cx.update_global::<BarqUiGlobalState, _>(|state, _cx| {
        state.cockpit.apply_forge_onboarding(status);
        state.cockpit_window
    });
    if let Some(handle) = existing_window {
        let status_clone = status.clone();
        if handle
            .update(cx, |view, _window, cx| {
                view.state.apply_forge_onboarding(&status_clone);
                cx.notify();
            })
            .is_err()
        {
            update_global_state(cx, |state| {
                state.cockpit_window = None;
            });
        }
    }
}

/// Updates global Cockpit state and any open Cockpit window with pinned `forge-cortex` tool count.
pub fn update_cockpit_cortex_probe(
    cx: &mut gpui::App,
    repo_root: &std::path::Path,
    probe: &barq_forge::CortexProbeSummary,
) {
    ensure_global_state(cx);
    let existing_window = cx.update_global::<BarqUiGlobalState, _>(|state, _cx| {
        state.cockpit.apply_forge_cortex_probe(repo_root, probe);
        state.cockpit_window
    });
    if let Some(handle) = existing_window {
        let repo_root_buf = repo_root.to_path_buf();
        let probe_clone = probe.clone();
        if handle
            .update(cx, |view, _window, cx| {
                view.state
                    .apply_forge_cortex_probe(&repo_root_buf, &probe_clone);
                cx.notify();
            })
            .is_err()
        {
            update_global_state(cx, |state| {
                state.cockpit_window = None;
            });
        }
    }
}

/// Updates global Cockpit state and any open Cockpit window with bundled ForgeKit catalog counts.
pub fn update_cockpit_catalog(cx: &mut gpui::App, catalog: ForgeCatalogSummary) {
    ensure_global_state(cx);
    let existing_window = cx.update_global::<BarqUiGlobalState, _>(|state, _cx| {
        state.cockpit.forge_catalog = Some(catalog.clone());
        state.cockpit_window
    });
    if let Some(handle) = existing_window
        && handle
            .update(cx, |view, _window, cx| {
                view.state.forge_catalog = Some(catalog);
                cx.notify();
            })
            .is_err()
    {
        update_global_state(cx, |state| {
            state.cockpit_window = None;
        });
    }
}

/// Pushes the user's per-guard modes into the Cockpit so the strip and the sweep use them.
pub fn update_cockpit_guard_policy(cx: &mut gpui::App, policy: barq_forge::GuardPolicy) {
    ensure_global_state(cx);
    let existing_window = cx.update_global::<BarqUiGlobalState, _>(|state, _cx| {
        state.cockpit.guard_policy = policy.clone();
        state.cockpit_window
    });
    if let Some(handle) = existing_window
        && handle
            .update(cx, |view, _window, cx| {
                view.state.guard_policy = policy;
                cx.notify();
            })
            .is_err()
    {
        update_global_state(cx, |state| {
            state.cockpit_window = None;
        });
    }
}

/// Updates global Cockpit state and any open Cockpit window with native ForgeKit guard check results.
pub fn update_cockpit_guards(cx: &mut gpui::App, guards: Vec<GuardStatusBadge>) {
    ensure_global_state(cx);
    let existing_window = cx.update_global::<BarqUiGlobalState, _>(|state, _cx| {
        state.cockpit.guard_results = guards.clone();
        state.cockpit_window
    });
    if let Some(handle) = existing_window
        && handle
            .update(cx, |view, _window, cx| {
                view.state.guard_results = guards;
                cx.notify();
            })
            .is_err()
    {
        update_global_state(cx, |state| {
            state.cockpit_window = None;
        });
    }
}

/// Mizan connection settings mirrored from the user's `barq.*` settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MizanSettingsSnapshot {
    pub enabled: bool,
    pub server_url: String,
    pub mode: String,
}

/// Records the user's Mizan settings so read-only surfaces (welcome, panel, status bar) show
/// what is actually configured. Returns `true` when something changed and a re-probe is due.
pub fn sync_mizan_settings(cx: &mut gpui::App, settings: MizanSettingsSnapshot) -> bool {
    ensure_global_state(cx);
    let current = &cx.global::<BarqUiGlobalState>().cockpit;
    let unchanged = current.mizan_enabled == settings.enabled
        && current.mizan_server_url == settings.server_url
        && current.mizan_mode == settings.mode;
    if unchanged {
        return false;
    }
    update_global_state(cx, |state| {
        state.cockpit.mizan_enabled = settings.enabled;
        state.cockpit.mizan_server_url = settings.server_url;
        state.cockpit.mizan_mode = settings.mode;
        state.cockpit.mizan_key_present = None;
        state.cockpit.mizan_reachable = None;
        state.cockpit.mizan_version = None;
        state.cockpit.keychain_status = None;
        state.cockpit.mizan_health_status = None;
    });
    true
}

/// Records `barq.mizan_show_cost`. Apart from `sync_mizan_settings` because it changes only what
/// is drawn: it must not start a new connection probe, which reads the Keychain.
pub fn set_mizan_show_cost(cx: &mut gpui::App, show: bool) {
    if mizan_show_cost(cx) != show {
        update_global_state(cx, |state| state.cockpit.mizan_show_cost = show);
    }
}

pub fn mizan_show_cost(cx: &gpui::App) -> bool {
    cx.try_global::<BarqUiGlobalState>()
        .is_none_or(|state| state.cockpit.mizan_show_cost)
}

/// Records the model of the Mizan thread used last, for the Cockpit.
pub fn set_mizan_model(cx: &mut gpui::App, model: String) {
    ensure_global_state(cx);
    let last = &cx.global::<BarqUiGlobalState>().cockpit.mizan_model;
    if last.as_ref() != Some(&model) {
        update_global_state(cx, |state| state.cockpit.mizan_model = Some(model));
    }
}

/// Newest probe wins: a slow probe for an old URL must not overwrite a newer result.
static MIZAN_PROBE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const MIZAN_PROBE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(400);

/// Asks `barq-daemon mizan-status` whether a key exists and the server answers, then stores the
/// outcome in the shared cockpit state. Debounced, and skipped entirely while Mizan is disabled.
pub fn refresh_mizan_status(cx: &mut gpui::App) {
    use std::sync::atomic::Ordering;
    ensure_global_state(cx);
    let generation = MIZAN_PROBE_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let cockpit = &cx.global::<BarqUiGlobalState>().cockpit;
    let (enabled, url, mode) = (
        cockpit.mizan_enabled,
        cockpit.mizan_server_url.clone(),
        cockpit.mizan_mode.clone(),
    );
    if !enabled {
        update_global_state(cx, |state| {
            state
                .cockpit
                .apply_mizan_status(Ok(serde_json::json!({ "enabled": false })));
        });
        return;
    }
    cx.spawn(async move |cx| {
        cx.background_executor().timer(MIZAN_PROBE_DEBOUNCE).await;
        if MIZAN_PROBE_GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }
        let result = cx
            .background_spawn(async move {
                block_on_daemon(async move {
                    BarqDaemonClient::discover()
                        .fetch_mizan_status(enabled, &url, &mode)
                        .await
                })
            })
            .await;
        cx.update(|cx| {
            if MIZAN_PROBE_GENERATION.load(Ordering::SeqCst) == generation {
                update_global_state(cx, |state| state.cockpit.apply_mizan_status(result));
            }
        });
    })
    .detach();
}

/// Mirrors the configured caps into the shared cockpit state. Takes the raw settings values and
/// applies the same fill-and-validate rule the agent daemon's launcher uses; invalid caps become
/// `None`, which the daemon reads as its own defaults. Returns `true` when they changed, so the
/// caller knows the meter is due a refresh.
pub fn sync_budget_caps(
    cx: &mut gpui::App,
    task_usd: Option<f32>,
    daily_usd: Option<f32>,
    alert_percent: Option<u32>,
) -> bool {
    let caps = barq_router::BudgetCaps::from_optional(
        task_usd.map(f64::from),
        daily_usd.map(f64::from),
        alert_percent.and_then(|percent| u8::try_from(percent).ok()),
    )
    .ok();
    ensure_global_state(cx);
    if cx.global::<BarqUiGlobalState>().cockpit.budget_caps == caps {
        return false;
    }
    update_global_state(cx, |state| state.cockpit.budget_caps = caps);
    true
}

/// Newest refresh wins: a slow read started before a settings change must not overwrite a newer one.
static BUDGET_REFRESH_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
const BUDGET_REFRESH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(400);

/// Reads the configured caps and today's spend from `barq-daemon budget-status` and stores only
/// the meter in the shared cockpit state, which is what the welcome page and the Mizan panel's
/// "Budget cap" cards render. A failed read leaves the last figures in place and says so in the
/// Cockpit's status line rather than showing zeros.
pub fn refresh_budget_meter(cx: &mut gpui::App) {
    use std::sync::atomic::Ordering;
    ensure_global_state(cx);
    let generation = BUDGET_REFRESH_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let caps = cx.global::<BarqUiGlobalState>().cockpit.budget_caps;
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(BUDGET_REFRESH_DEBOUNCE)
            .await;
        if BUDGET_REFRESH_GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }
        let result = cx
            .background_spawn(async move {
                block_on_daemon(async move {
                    BarqDaemonClient::discover().fetch_budget_status(caps).await
                })
            })
            .await;
        cx.update(|cx| {
            if BUDGET_REFRESH_GENERATION.load(Ordering::SeqCst) != generation {
                return;
            }
            update_global_state(cx, |state| match &result {
                Ok(status) => state.cockpit.apply_budget_status(status),
                Err(error) => {
                    state.cockpit.last_refresh_status =
                        Some(format!("budget refresh error: {error}"));
                }
            });
        });
    })
    .detach();
}

/// Clone of the shared cockpit state for read-only rendering outside this crate.
pub fn cockpit_state(cx: &gpui::App) -> CockpitState {
    if !cx.has_global::<BarqUiGlobalState>() {
        return CockpitState::default();
    }
    cx.global::<BarqUiGlobalState>().cockpit.clone()
}

/// Returns a compact summary of the active Mizan workflow stage, ForgeKit status, guards, and spend
/// for the workspace bottom status bar strip.
pub fn cockpit_status_strip_summary(cx: &gpui::App) -> BarqStripSummary {
    if !cx.has_global::<BarqUiGlobalState>() {
        return BarqStripSummary::default();
    }
    cx.global::<BarqUiGlobalState>()
        .cockpit
        .status_strip_summary()
}

/// Opens (or focuses if already open) the native GPUI Barq SDD Spec Pane window.
pub fn open_sdd_window(cx: &mut gpui::App) {
    ensure_global_state(cx);
    let (existing_window, doc) = {
        let state = cx.global::<BarqUiGlobalState>();
        (
            state.sdd_window,
            state
                .active_sdd
                .clone()
                .unwrap_or_else(default_sdd_document),
        )
    };
    let complexity = default_sdd_complexity();

    if let Some(handle) = existing_window {
        let doc_for_update = doc.clone();
        if handle
            .update(cx, |view, window, cx| {
                view.mode = select_workflow_mode(&complexity);
                view.spec = doc_for_update;
                window.activate_window();
                cx.notify();
            })
            .is_ok()
        {
            update_global_state(cx, |state| {
                state.sdd_visible = true;
            });
            return;
        }
        update_global_state(cx, |state| {
            state.sdd_window = None;
        });
    }

    let options = barq_window_options("Barq SDD Spec Pane", 780.0, 600.0, cx);
    let open_task = cx.open_window(options, move |window, cx| {
        window.set_window_title("Barq SDD Spec Pane");
        cx.new(|_| SddSpecPaneView::new(&complexity, doc))
    });

    cx.spawn(async move |cx| match open_task.await {
        Ok(handle) => {
            cx.update(|cx| {
                update_global_state(cx, |state| {
                    state.sdd_window = Some(handle);
                    state.sdd_visible = true;
                });
            });
        }
        Err(error) => {
            eprintln!("barq_ui: failed to open Barq SDD Spec Pane window: {error:#}");
            cx.update(|cx| {
                update_global_state(cx, |state| {
                    state.sdd_window = None;
                    state.sdd_visible = false;
                });
            });
        }
    })
    .detach();
}

/// Initializes Barq UI subsystems and registers global state and action handlers with GPUI `App`.
pub fn init(cx: &mut gpui::App) {
    ensure_global_state(cx);

    cx.on_action(|_: &ToggleBarqCockpit, cx| {
        ensure_global_state(cx);
        let existing = cx.global::<BarqUiGlobalState>().cockpit_window;
        if close_window_if_open(existing, cx) {
            update_global_state(cx, |state| {
                state.cockpit_window = None;
                state.cockpit_visible = false;
            });
        } else {
            update_global_state(cx, |state| {
                state.cockpit_window = None;
                state.cockpit_visible = true;
            });
            open_cockpit_window(cx);
        }
    });
    cx.on_action(|_: &ToggleSddPane, cx| {
        ensure_global_state(cx);
        let existing = cx.global::<BarqUiGlobalState>().sdd_window;
        if close_window_if_open(existing, cx) {
            update_global_state(cx, |state| {
                state.sdd_window = None;
                state.sdd_visible = false;
            });
        } else {
            update_global_state(cx, |state| {
                state.sdd_window = None;
                state.sdd_visible = true;
            });
            open_sdd_window(cx);
        }
    });
    cx.on_action(|_: &PauseActiveAgent, cx| {
        update_global_state(cx, BarqUiGlobalState::pause_agent);
        if let Some(window) = cx.global::<BarqUiGlobalState>().cockpit_window
            && let Err(error) = window.update(cx, |view, _window, cx| {
                view.state.control.pause();
                view.state.last_control_error = None;
                cx.notify();
            })
        {
            eprintln!("barq_ui: failed to sync cockpit window on pause: {error:#}");
            update_global_state(cx, |state| {
                state.cockpit_window = None;
            });
        }
    });
    cx.on_action(|_: &StopActiveAgent, cx| {
        update_global_state(cx, BarqUiGlobalState::stop_agent);
        if let Some(window) = cx.global::<BarqUiGlobalState>().cockpit_window
            && let Err(error) = window.update(cx, |view, _window, cx| {
                view.state.control.stop_by_user();
                view.state.last_control_error = None;
                cx.notify();
            })
        {
            eprintln!("barq_ui: failed to sync cockpit window on stop: {error:#}");
            update_global_state(cx, |state| {
                state.cockpit_window = None;
            });
        }
    });
}

/// The cost line under the agent panel. `turn` is `(usd, estimated)` for the latest turn when the
/// agent sent one; `session_estimated` marks the total. An estimate is marked `est.` (a `~` was
/// read as a minus sign) and never passes for a bill. With no turn figure the text is what the
/// panel showed before Barq sent one.
pub fn session_cost_label(
    session_usd: f64,
    currency: &str,
    turn: Option<(f64, bool)>,
    session_estimated: bool,
) -> String {
    let amount = |usd: f64, estimated: bool| {
        let mark = if estimated { "est. " } else { "" };
        if usd > 0.0 && usd < 0.0001 {
            return format!("{mark}<0.0001 {currency}");
        }
        let precision = if usd > 0.0 && usd < 0.01 { 4 } else { 2 };
        format!("{mark}{usd:.precision$} {currency}")
    };
    let session = amount(session_usd, session_estimated);
    match turn {
        Some((turn_usd, turn_estimated)) => format!(
            "{} this turn · {session} session",
            amount(turn_usd, turn_estimated)
        ),
        None => session,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    #[test]
    fn a_session_cost_without_a_turn_figure_reads_exactly_as_it_did_before() {
        assert_eq!(session_cost_label(0.42, "USD", None, false), "0.42 USD");
        assert_eq!(session_cost_label(0.0042, "USD", None, false), "0.0042 USD");
        // Four digits only below a cent, as before.
        assert_eq!(session_cost_label(0.0205, "USD", None, false), "0.02 USD");
        assert_eq!(session_cost_label(0.0, "USD", None, false), "0.00 USD");
    }

    #[test]
    fn a_cost_too_small_to_print_never_reads_as_zero() {
        assert_eq!(
            session_cost_label(0.0001, "USD", Some((0.000002, true)), false),
            "est. <0.0001 USD this turn · 0.0001 USD session"
        );
    }

    #[test]
    fn an_estimate_is_marked_and_never_passes_for_a_bill() {
        assert_eq!(session_cost_label(0.42, "USD", None, true), "est. 0.42 USD");
        assert_eq!(
            session_cost_label(0.0021, "USD", Some((0.0008, true)), true),
            "est. 0.0008 USD this turn · est. 0.0021 USD session"
        );
    }

    #[test]
    fn a_reported_turn_cost_shows_the_turn_and_the_session_without_a_mark() {
        assert_eq!(
            session_cost_label(0.0084, "USD", Some((0.0042, false)), false),
            "0.0042 USD this turn · 0.0084 USD session"
        );
    }

    #[test]
    fn a_billed_turn_in_a_session_that_had_an_estimate_flags_only_the_total() {
        assert_eq!(
            session_cost_label(0.0063, "USD", Some((0.0042, false)), true),
            "0.0042 USD this turn · est. 0.0063 USD session"
        );
    }

    #[test]
    fn mizan_status_probe_result_maps_to_visible_state() {
        let mut state = CockpitState::default();
        state.apply_mizan_status(Ok(serde_json::json!({
            "key_present": true, "reachable": true, "version": "1.2.3", "detail": "ok"
        })));
        assert_eq!(state.mizan_key_present, Some(true));
        assert_eq!(state.mizan_reachable, Some(true));
        assert_eq!(state.mizan_version.as_deref(), Some("1.2.3"));
        assert_eq!(
            state.mizan_health_status.as_deref(),
            Some("Server reachable")
        );

        state.apply_mizan_status(Ok(serde_json::json!({
            "key_present": false, "reachable": false, "detail": "timeout"
        })));
        assert_eq!(
            state.keychain_status.as_deref(),
            Some("No API key in Keychain")
        );
        assert_eq!(
            state.mizan_health_status.as_deref(),
            Some("Server unreachable: timeout")
        );

        state.apply_mizan_status(Err("daemon missing".to_string()));
        assert_eq!(state.mizan_key_present, None);
        assert_eq!(state.mizan_reachable, None);
        assert_eq!(state.keychain_status.as_deref(), Some("Probe error"));

        state.mizan_enabled = false;
        state.apply_mizan_status(Ok(serde_json::json!({"reachable": true})));
        assert_eq!(
            state.mizan_health_status.as_deref(),
            Some("Mizan disabled in settings")
        );
    }

    #[test]
    fn external_control_gate_enforces_stop_pause_and_steer_outside_model() {
        let mut state = CockpitState::default();
        assert!(state.control.can_dispatch_turn());

        state.control.pause();
        assert!(!state.control.can_dispatch_turn());
        state.control.resume().expect("resume from pause");
        assert!(state.control.can_dispatch_turn());

        state.inject_steer("Focus only on barq_router");
        assert_eq!(
            state.drain_steers(),
            vec!["Focus only on barq_router".to_string()]
        );
        assert!(state.drain_steers().is_empty());

        state.control.stop_by_user();
        assert!(!state.control.can_dispatch_turn());
        assert!(state.control.resume().is_err());

        let mut budget_gate = ExternalControlGate::default();
        budget_gate.stop_by_budget();
        assert!(!budget_gate.can_dispatch_turn());
        assert!(budget_gate.resume().is_err());
    }

    #[test]
    fn cockpit_handles_worktree_merge_discard_and_hikmah_conflict_resolution() {
        let mut competing = BTreeMap::new();
        competing.insert("5432".to_string(), vec!["t1".to_string()]);
        competing.insert("5433".to_string(), vec!["t2".to_string()]);

        let mut state = CockpitState {
            worktrees: vec![
                WorktreeCard {
                    task_id: "wt-pass".to_string(),
                    branch_name: "agent/pass".to_string(),
                    port: 41001,
                    verify_verdict: "PASS".to_string(),
                    lean_warning: false,
                    changed_files: vec!["src/lib.rs".to_string()],
                    action_state: WorktreeActionState::Pending,
                },
                WorktreeCard {
                    task_id: "wt-fail".to_string(),
                    branch_name: "agent/fail".to_string(),
                    port: 41002,
                    verify_verdict: "FAIL".to_string(),
                    lean_warning: true,
                    changed_files: vec!["src/bad.rs".to_string()],
                    action_state: WorktreeActionState::Pending,
                },
            ],
            conflicts: vec![ConflictQueueItem {
                claim_key: "db.port".to_string(),
                competing_values: competing,
                resolution: ConflictResolution::Pending,
            }],
            ..CockpitState::default()
        };

        // Failing worktrees cannot be merged via cockpit; only discarded.
        assert!(!state.merge_worktree("wt-fail"));
        assert!(state.discard_worktree("wt-fail"));
        assert!(state.merge_worktree("wt-pass"));

        assert!(state.resolve_conflict(
            "db.port",
            ConflictResolution::AcceptValue {
                value: "5433".to_string()
            }
        ));
        assert!(matches!(
            state.conflicts[0].resolution,
            ConflictResolution::AcceptValue { ref value } if value == "5433"
        ));
    }

    #[test]
    fn sdd_auto_bypass_routes_small_fixes_to_quick_edit_and_complex_changes_to_sdd() {
        let small_fix = TaskComplexity {
            files_touched: 2,
            touches_public_api: false,
            touches_schema_or_db: false,
            touches_auth_or_security: false,
        };
        assert_eq!(select_workflow_mode(&small_fix), WorkflowMode::QuickEdit);

        let schema_change = TaskComplexity {
            files_touched: 1,
            touches_public_api: false,
            touches_schema_or_db: true,
            touches_auth_or_security: false,
        };
        assert_eq!(
            select_workflow_mode(&schema_change),
            WorkflowMode::SpecDriven
        );

        let multi_file = TaskComplexity {
            files_touched: 4,
            touches_public_api: false,
            touches_schema_or_db: false,
            touches_auth_or_security: false,
        };
        assert_eq!(select_workflow_mode(&multi_file), WorkflowMode::SpecDriven);
    }

    #[test]
    fn sdd_generates_ears_requirements_design_and_parallel_wave_tasks_md() {
        let spec = SddSpecDocument {
            feature_name: "Barq Cockpit".to_string(),
            active_role: SprintContractRole::Planner,
            requirements: vec![EarsRequirement {
                id: "REQ-1".to_string(),
                when_condition: "the user clicks Stop".to_string(),
                system_shall: "halt agent dispatch before the next LLM call".to_string(),
            }],
            non_goals: vec!["No arbitrary HTML/XSS extension webviews".to_string()],
            design_interfaces: vec!["ExternalControlGate::stop_by_user".to_string()],
            tasks: vec![
                SddTaskNode {
                    id: "T1".to_string(),
                    title: "Build gate".to_string(),
                    depends_on: Vec::new(),
                    completed: true,
                },
                SddTaskNode {
                    id: "T2".to_string(),
                    title: "Build meters".to_string(),
                    depends_on: Vec::new(),
                    completed: false,
                },
                SddTaskNode {
                    id: "T3".to_string(),
                    title: "Wire GPUI panel".to_string(),
                    depends_on: vec!["T1".to_string(), "T2".to_string()],
                    completed: false,
                },
            ],
        };

        let waves = spec.parallel_waves();
        assert_eq!(waves.len(), 2);
        assert_eq!(waves[0].len(), 2);
        assert_eq!(waves[1].len(), 1);
        assert_eq!(waves[1][0].id, "T3");

        let temp_dir = TempDir::new().expect("temp dir");
        spec.write_to_dir(temp_dir.path()).expect("write sdd files");

        let req_md =
            std::fs::read_to_string(temp_dir.path().join("requirements.md")).expect("req.md");
        let tasks_md = std::fs::read_to_string(temp_dir.path().join("tasks.md")).expect("tasks.md");
        assert!(req_md.contains("WHEN the user clicks Stop, THE SYSTEM SHALL halt agent dispatch"));
        assert!(req_md.contains("## Non-Goals"));
        assert!(tasks_md.contains("## Wave 1"));
        assert!(tasks_md.contains("## Wave 2"));
    }

    #[test]
    fn barq_ui_global_state_transitions_and_external_control_enforcement() {
        let mut state = BarqUiGlobalState::default();
        assert!(!state.cockpit_visible);
        assert!(!state.sdd_visible);
        assert!(state.active_sdd.is_none());
        assert!(state.cockpit.control.can_dispatch_turn());

        state.toggle_cockpit();
        assert!(state.cockpit_visible);
        state.toggle_cockpit();
        assert!(!state.cockpit_visible);

        state.toggle_sdd();
        assert!(state.sdd_visible);
        state.toggle_sdd();
        assert!(!state.sdd_visible);

        state.pause_agent();
        assert_eq!(state.cockpit.control.state, AgentRunState::Paused);
        assert!(!state.cockpit.control.can_dispatch_turn());

        state.cockpit.control.resume().expect("resume from pause");
        assert_eq!(state.cockpit.control.state, AgentRunState::Running);
        assert!(state.cockpit.control.can_dispatch_turn());

        state.stop_agent();
        assert_eq!(state.cockpit.control.state, AgentRunState::StoppedByUser);
        assert!(!state.cockpit.control.can_dispatch_turn());
        assert!(state.cockpit.control.resume().is_err());

        // Pausing after a user stop must not override StoppedByUser.
        state.pause_agent();
        assert_eq!(state.cockpit.control.state, AgentRunState::StoppedByUser);

        // Verify init matches the GPUI app initialization signature.
        let _init_fn: fn(&mut gpui::App) = init;
    }

    #[test]
    fn governance_badge_parses_verdicts_and_formats_lean_warning_summary_and_colors() {
        let cases = [
            ("PASS", BadgeVerifyVerdict::Pass, "PASS", 0x2ea043),
            ("pass", BadgeVerifyVerdict::Pass, "PASS", 0x2ea043),
            ("FAIL", BadgeVerifyVerdict::Fail, "FAIL", 0xf85149),
            ("fail", BadgeVerifyVerdict::Fail, "FAIL", 0xf85149),
            (
                "INCOMPLETE",
                BadgeVerifyVerdict::Incomplete,
                "INCOMPLETE",
                0xd29922,
            ),
            (
                "incomplete",
                BadgeVerifyVerdict::Incomplete,
                "INCOMPLETE",
                0xd29922,
            ),
            (
                "NOT_CONFIGURED",
                BadgeVerifyVerdict::NotConfigured,
                "NOT_CONFIGURED",
                0x8b949e,
            ),
            (
                "unknown",
                BadgeVerifyVerdict::NotConfigured,
                "NOT_CONFIGURED",
                0x8b949e,
            ),
        ];

        for (raw, expected_verdict, expected_label, expected_hex) in cases {
            let parsed = BadgeVerifyVerdict::from_str_lossy(raw);
            assert_eq!(parsed, expected_verdict);
            assert_eq!(parsed.label(), expected_label);

            let badge = GovernanceBadgeView::new(parsed, false, None);
            assert_eq!(badge.verdict_color_hex(), expected_hex);
            assert_eq!(badge.summary_text(), format!("verify={expected_label}"));
        }

        let lean_badge = GovernanceBadgeView::new(
            BadgeVerifyVerdict::Fail,
            true,
            Some("2 extra files modified".to_string()),
        );
        assert_eq!(lean_badge.verdict_color_hex(), 0xf85149);
        assert_eq!(
            lean_badge.summary_text(),
            "verify=FAIL | LEAN: scope creep | 2 extra files modified"
        );
    }

    #[test]
    fn cockpit_apply_daemon_json_hydrates_meter_worktrees_conflicts_steers_and_run_state() {
        let mut state = CockpitState::default();
        let json = r#"{
            "task_spent_usd": 1.25,
            "per_task_limit_usd": 5.0,
            "daily_spent_usd": 4.5,
            "daily_limit_usd": 25.0,
            "cache_hit_ratio": 0.72,
            "thinking_tokens": 8192,
            "worktrees": [
                {
                    "task_id": "wt-1",
                    "branch_name": "agent/wt-1",
                    "port": 41010,
                    "verify_verdict": "PASS",
                    "lean_warning": false,
                    "changed_files": ["crates/barq_ui/src/cockpit.rs"],
                    "action_state": "pending"
                }
            ],
            "conflicts": [
                {
                    "claim_key": "api.port",
                    "competing_values": {
                        "8080": ["trace-a"],
                        "8081": ["trace-b"]
                    },
                    "resolution": { "resolution": "pending" }
                }
            ],
            "pending_steers": ["Keep diff minimal"],
            "control_state": "paused"
        }"#;

        state
            .apply_daemon_json(json)
            .expect("valid cockpit daemon snapshot json");

        assert!((state.meter.task_spent_usd - 1.25).abs() < f64::EPSILON);
        assert!((state.meter.per_task_limit_usd - 5.0).abs() < f64::EPSILON);
        assert!((state.meter.daily_spent_usd - 4.5).abs() < f64::EPSILON);
        assert!((state.meter.daily_limit_usd - 25.0).abs() < f64::EPSILON);
        assert!((state.meter.cache_hit_ratio - 0.72).abs() < f64::EPSILON);
        assert_eq!(state.meter.thinking_tokens, 8192);
        assert_eq!(state.worktrees.len(), 1);
        assert_eq!(state.worktrees[0].task_id, "wt-1");
        assert_eq!(state.conflicts.len(), 1);
        assert_eq!(state.conflicts[0].claim_key, "api.port");
        assert_eq!(state.pending_steers, vec!["Keep diff minimal".to_string()]);
        assert_eq!(state.control.state, AgentRunState::Paused);
    }

    #[test]
    fn sdd_write_to_dir_and_read_from_dir_roundtrip_preserves_fields_and_completed_tasks() {
        let mut spec = SddSpecDocument {
            feature_name: "Cockpit Governance".to_string(),
            active_role: SprintContractRole::Generator,
            requirements: vec![
                EarsRequirement {
                    id: "REQ-1".to_string(),
                    when_condition: "a worktree completes verification".to_string(),
                    system_shall: "render a GovernanceBadgeView pill".to_string(),
                },
                EarsRequirement {
                    id: "REQ-2".to_string(),
                    when_condition: "the user clicks Stop".to_string(),
                    system_shall: "transition ExternalControlGate to StoppedByUser".to_string(),
                },
            ],
            non_goals: vec![
                "No direct shell execution from UI".to_string(),
                "No silent error suppression".to_string(),
            ],
            design_interfaces: vec![
                "GovernanceBadgeView::new".to_string(),
                "CockpitState::apply_daemon_json".to_string(),
            ],
            tasks: vec![
                SddTaskNode {
                    id: "T1".to_string(),
                    title: "Create badge component".to_string(),
                    depends_on: Vec::new(),
                    completed: false,
                },
                SddTaskNode {
                    id: "T2".to_string(),
                    title: "Add daemon snapshot parser".to_string(),
                    depends_on: Vec::new(),
                    completed: false,
                },
                SddTaskNode {
                    id: "T3".to_string(),
                    title: "Wire interactive buttons".to_string(),
                    depends_on: vec!["T1".to_string(), "T2".to_string()],
                    completed: false,
                },
            ],
        };

        assert!(spec.mark_task_completed("T2"));
        assert!(!spec.mark_task_completed("T999"));

        let temp_dir = TempDir::new().expect("temp dir");
        spec.write_to_dir(temp_dir.path()).expect("write sdd dir");

        let reloaded = SddSpecDocument::read_from_dir(temp_dir.path()).expect("read sdd dir");
        assert_eq!(reloaded.feature_name, spec.feature_name);
        assert_eq!(reloaded.active_role, SprintContractRole::Generator);
        assert_eq!(reloaded.requirements, spec.requirements);
        assert_eq!(reloaded.non_goals, spec.non_goals);
        assert_eq!(reloaded.design_interfaces, spec.design_interfaces);
        assert_eq!(reloaded.tasks, spec.tasks);
        assert_eq!(reloaded.parallel_waves().len(), 2);
        assert!(!reloaded.tasks[0].completed);
        assert!(reloaded.tasks[1].completed);
        assert!(!reloaded.tasks[2].completed);
    }

    #[test]
    fn default_sdd_document_fallback_and_window_toggle_state_transitions() {
        let doc = default_sdd_document();
        let complexity = default_sdd_complexity();
        assert!(!doc.feature_name.is_empty());
        assert_eq!(doc.active_role, SprintContractRole::Planner);
        assert!(!doc.requirements.is_empty());
        assert!(!doc.tasks.is_empty());
        assert!(complexity.files_touched >= 3);
        assert_eq!(select_workflow_mode(&complexity), WorkflowMode::SpecDriven);

        let pane_view = SddSpecPaneView::new(&complexity, doc.clone());
        assert_eq!(pane_view.mode, WorkflowMode::SpecDriven);
        assert_eq!(pane_view.spec, doc);

        let mut state = BarqUiGlobalState::default();
        assert!(state.cockpit_window.is_none());
        assert!(state.sdd_window.is_none());
        assert!(!state.cockpit_visible);
        assert!(!state.sdd_visible);

        state.toggle_cockpit();
        assert!(state.cockpit_visible);
        assert!(state.cockpit_window.is_none());

        state.toggle_sdd();
        assert!(state.sdd_visible);
        assert!(state.sdd_window.is_none());

        let fallback_doc = state
            .active_sdd
            .clone()
            .unwrap_or_else(default_sdd_document);
        assert_eq!(fallback_doc, default_sdd_document());

        state.toggle_cockpit();
        state.toggle_sdd();
        assert!(!state.cockpit_visible);
        assert!(!state.sdd_visible);

        let _open_cockpit_fn: fn(&mut gpui::App) = open_cockpit_window;
        let _open_sdd_fn: fn(&mut gpui::App) = open_sdd_window;
    }

    #[test]
    fn budget_utilization_ratio_clamps_and_handles_invalid_inputs() {
        assert!((budget_utilization_ratio(0.0, 5.0) - 0.0).abs() < f64::EPSILON);
        assert!((budget_utilization_ratio(2.5, 5.0) - 0.5).abs() < f64::EPSILON);
        assert!((budget_utilization_ratio(5.0, 5.0) - 1.0).abs() < f64::EPSILON);
        assert!((budget_utilization_ratio(12.0, 5.0) - 1.0).abs() < f64::EPSILON);
        assert!((budget_utilization_ratio(-1.0, 5.0) - 0.0).abs() < f64::EPSILON);

        assert!((budget_utilization_ratio(1.0, 0.0) - 0.0).abs() < f64::EPSILON);
        assert!((budget_utilization_ratio(1.0, -10.0) - 0.0).abs() < f64::EPSILON);
        assert!((budget_utilization_ratio(f64::NAN, 5.0) - 0.0).abs() < f64::EPSILON);
        assert!((budget_utilization_ratio(1.0, f64::NAN) - 0.0).abs() < f64::EPSILON);
        assert!((budget_utilization_ratio(f64::INFINITY, 5.0) - 0.0).abs() < f64::EPSILON);
        assert!((budget_utilization_ratio(1.0, f64::INFINITY) - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn merge_worktree_with_feedback_records_explicit_error_for_non_pass_verdict() {
        let mut state = CockpitState {
            worktrees: vec![
                WorktreeCard {
                    task_id: "wt-incomplete".to_string(),
                    branch_name: "agent/incomplete".to_string(),
                    port: 41003,
                    verify_verdict: "INCOMPLETE".to_string(),
                    lean_warning: false,
                    changed_files: vec!["crates/barq_ui/src/cockpit.rs".to_string()],
                    action_state: WorktreeActionState::Pending,
                },
                WorktreeCard {
                    task_id: "wt-pass".to_string(),
                    branch_name: "agent/pass".to_string(),
                    port: 41004,
                    verify_verdict: "PASS".to_string(),
                    lean_warning: false,
                    changed_files: vec!["crates/barq_ui/src/sdd.rs".to_string()],
                    action_state: WorktreeActionState::Pending,
                },
            ],
            ..CockpitState::default()
        };

        assert!(!state.merge_worktree_with_feedback("wt-incomplete"));
        assert_eq!(
            state.worktrees[0].action_state,
            WorktreeActionState::Pending
        );
        assert_eq!(
            state.last_control_error.as_deref(),
            Some("Cannot merge wt-incomplete: verify verdict is INCOMPLETE (PASS required)")
        );

        assert!(state.merge_worktree_with_feedback("wt-pass"));
        assert_eq!(state.worktrees[1].action_state, WorktreeActionState::Merged);
        assert!(state.last_control_error.is_none());
    }

    #[test]
    fn submit_steer_draft_trims_queues_clears_and_skips_blank() {
        let mut state = CockpitState::default();
        assert!(state.steer_draft.is_empty());

        state.steer_draft = "   \t\n  ".to_string();
        assert_eq!(state.submit_steer_draft(), None);
        assert!(state.pending_steers.is_empty());

        state.steer_draft = "  Focus on sdd.rs wave toggles  ".to_string();
        assert_eq!(
            state.submit_steer_draft(),
            Some("Focus on sdd.rs wave toggles".to_string())
        );
        assert!(state.steer_draft.is_empty());
        assert_eq!(
            state.pending_steers,
            vec!["Focus on sdd.rs wave toggles".to_string()]
        );
    }

    #[test]
    fn sdd_toggle_task_completed_and_disk_roundtrip_persists_state() {
        let mut spec = default_sdd_document();
        assert!(!spec.tasks[0].completed);

        assert!(spec.toggle_task_completed("T1"));
        assert!(spec.tasks[0].completed);
        assert!(!spec.toggle_task_completed("T-UNKNOWN"));

        let temp_dir = TempDir::new().expect("temp dir");
        spec.write_to_dir(temp_dir.path())
            .expect("write initial sdd");
        let reloaded = SddSpecDocument::read_from_dir(temp_dir.path()).expect("read initial sdd");
        assert!(reloaded.tasks[0].completed);

        let mut updated = reloaded;
        assert!(updated.toggle_task_completed("T1"));
        assert!(!updated.tasks[0].completed);
        updated
            .write_to_dir(temp_dir.path())
            .expect("write toggled sdd");

        let reloaded_again =
            SddSpecDocument::read_from_dir(temp_dir.path()).expect("read toggled sdd");
        assert!(!reloaded_again.tasks[0].completed);

        let complexity = default_sdd_complexity();
        let pane_view = SddSpecPaneView::new(&complexity, reloaded_again)
            .with_spec_dir(temp_dir.path().to_path_buf());
        assert_eq!(pane_view.spec_dir, Some(temp_dir.path().to_path_buf()));
        assert!(pane_view.last_io_status.is_none());
    }

    #[test]
    fn cockpit_forge_onboarding_preserves_zero_write_consent_and_doctor_status() {
        let temp_dir = TempDir::new().expect("temp dir");
        std::fs::write(temp_dir.path().join("CLAUDE.md"), "# Rules").expect("write CLAUDE.md");

        let status = barq_forge::detect_workspace_onboarding(temp_dir.path());
        assert!(status.consent_required);
        assert!(!temp_dir.path().join(".forge").exists());

        let mut state = CockpitState::default();
        state.apply_forge_onboarding(&status);
        let card = state.forge_onboarding.as_ref().expect("card set");
        assert!(card.consent_pending);
        assert!(!card.consent_dismissed);
        assert!(!card.forge_dir_present);
        assert!(!card.shadow_warnings.is_empty());

        state.dismiss_forge_onboarding();
        assert!(
            state
                .forge_onboarding
                .as_ref()
                .expect("card set")
                .consent_dismissed
        );

        let mut initialized = barq_forge::ForgeOnboardingStatus {
            repo_root: temp_dir.path().to_path_buf(),
            forge_dir_present: true,
            agents_md_present: true,
            claude_md_present: true,
            shadow_warnings: Vec::new(),
            consent_required: false,
            doctor: Some(barq_forge::ForgeDoctorReport {
                forgekit_version: Some("2.7.0".to_string()),
                node_version: Some("v24.22.1".to_string()),
                overall_ok: true,
                ok_count: 5,
                warn_count: 0,
                fail_count: 0,
                results: Vec::new(),
            }),
        };
        state.apply_forge_onboarding(&initialized);
        let probe = barq_forge::CortexProbeSummary {
            server_id: barq_forge::FORGE_CORTEX_SERVER_ID.to_string(),
            digest_sha256: "abc123".to_string(),
            verdict: "pinned_new".to_string(),
            tools: vec![barq_forge::CortexToolSummary {
                name: "substrate_check".to_string(),
                approval_policy: barq_forge::ToolApprovalPolicy::AutoApproveReadOnly,
            }],
        };
        state.apply_forge_cortex_probe(temp_dir.path(), &probe);

        let card = state.forge_onboarding.as_ref().expect("card set");
        assert!(!card.consent_pending);
        assert!(!card.consent_dismissed);
        assert_eq!(card.forgekit_version.as_deref(), Some("2.7.0"));
        assert_eq!(card.node_version.as_deref(), Some("v24.22.1"));
        assert_eq!(card.overall_ok, Some(true));
        assert!(card.cortex_pinned);
        assert_eq!(card.cortex_tools_count, 1);

        initialized.consent_required = false;
        assert!(!initialized.consent_required);
    }

    #[test]
    fn budget_meter_defaults_match_the_single_caps_source() {
        let caps = barq_router::BudgetCaps::default();
        let meter = SpendCacheMeter::default();
        assert_eq!(meter.per_task_limit_usd, caps.task_usd);
        assert_eq!(meter.daily_limit_usd, caps.daily_usd);
        assert_eq!(
            (meter.per_task_limit_usd, meter.daily_limit_usd),
            (5.0, 25.0)
        );

        let mut state = CockpitState::default();
        state
            .apply_daemon_json(
                r#"{"task_spent_usd":0.0,"per_task_limit_usd":1.0,"daily_spent_usd":0.0,
                    "daily_limit_usd":2.0,"cache_hit_ratio":0.0,"thinking_tokens":0}"#,
            )
            .expect("snapshot with caps");
        assert_eq!(
            (state.meter.per_task_limit_usd, state.meter.daily_limit_usd),
            (1.0, 2.0),
            "the meter must show the caps the daemon reports, not its own literals"
        );
    }

    #[test]
    fn cockpit_sakk_receipt_and_isnad_grade_badge_renders_only_when_provided() {
        let mut state = CockpitState::default();
        let without_attestation = r#"{
            "task_spent_usd": 0.1,
            "per_task_limit_usd": 5.0,
            "daily_spent_usd": 0.1,
            "daily_limit_usd": 50.0,
            "cache_hit_ratio": 0.5,
            "thinking_tokens": 0
        }"#;
        state
            .apply_daemon_json(without_attestation)
            .expect("parse without attestation");
        assert!(state.mizan_attestation.is_none());

        let with_attestation = r#"{
            "task_spent_usd": 0.2,
            "per_task_limit_usd": 5.0,
            "daily_spent_usd": 0.2,
            "daily_limit_usd": 50.0,
            "cache_hit_ratio": 0.6,
            "thinking_tokens": 12,
            "mizan_attestation": {
                "sakk_receipt": {
                    "receipt_id": "sakk-99",
                    "verified": true,
                    "sha256": "deadbeef1234567890"
                },
                "isnad_grade": "A"
            }
        }"#;
        state
            .apply_daemon_json(with_attestation)
            .expect("parse with attestation");
        let badge = state
            .mizan_attestation
            .as_ref()
            .expect("attestation present");
        assert_eq!(badge.isnad_grade.as_deref(), Some("A"));
        assert_eq!(
            badge.sakk_receipt.as_ref().map(|r| r.receipt_id.as_str()),
            Some("sakk-99")
        );
    }

    #[test]
    fn cockpit_workflow_steps_dhikr_catalog_guards_and_strip_summary() {
        let mut state = CockpitState::default();
        let default_summary = state.status_strip_summary();
        assert_eq!(default_summary.active_stage, "Ready");
        assert_eq!(default_summary.verify_label, "Pending");
        assert_eq!(default_summary.guards_blocked, 0);
        assert!(state.dhikr_memory_enabled);

        let payload = r#"{
            "task_spent_usd": 1.25,
            "per_task_limit_usd": 5.0,
            "daily_spent_usd": 2.5,
            "daily_limit_usd": 50.0,
            "cache_hit_ratio": 0.82,
            "thinking_tokens": 40,
            "workflow_steps": [
                { "stage": "fahm", "label": "Scanned repo", "status": "completed" },
                { "stage": "tadbir", "label": "Bounded edit plan", "detail": "2 files", "status": "running" }
            ],
            "dhikr_memory_enabled": false
        }"#;
        state
            .apply_daemon_json(payload)
            .expect("parse workflow json");
        assert_eq!(state.workflow_steps.len(), 2);
        assert!(!state.dhikr_memory_enabled);

        state.forge_catalog = Some(ForgeCatalogSummary {
            skills_count: 57,
            crew_count: 8,
            guards_count: 15,
            commands_count: 107,
        });
        state.guard_results = vec![
            GuardStatusBadge {
                guard: "secret_scan".to_string(),
                verdict: "allow".to_string(),
                detail: "clean".to_string(),
            },
            GuardStatusBadge {
                guard: "protect_paths".to_string(),
                verdict: "block".to_string(),
                detail: ".git/hooks/pre-commit".to_string(),
            },
        ];

        let summary = state.status_strip_summary();
        assert_eq!(summary.active_stage, "Tadbir");
        assert_eq!(summary.guards_blocked, 1);

        let registry = barq_forge::GuardRegistry::from_hooks_json(
            r#"{"hooks":{"Stop":[{"hooks":[{"args":["r.mjs","--event","Stop","lean-guard.sh"]}]}]}}"#,
        )
        .expect("registry");
        let user = [("lean-guard".to_string(), barq_forge::GuardMode::Off)].into();
        state.guard_policy = barq_forge::GuardPolicy::resolve(&registry, &user, None);
        assert_eq!(state.status_strip_summary().guards_disabled, 1);
        assert_eq!(summary.skills_count, 57);
        assert_eq!(summary.crew_count, 8);
        assert!((summary.task_spent_usd - 1.25).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn real_bundled_forgekit_preflight_and_doctor_hydrate_cockpit_and_status_strip() {
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates dir")
            .parent()
            .expect("repo root");
        let bundle_dir = repo_root.join("resources").join("forgekit");
        let node_bin = barq_forge::resolve_node_binary(None, true)
            .expect("Node >=22 available for real ForgeKit check");

        let client =
            barq_forge::ForgeClient::discover_with_options(barq_forge::ForgeDiscoveryOptions {
                explicit_node: Some(node_bin),
                explicit_resource_dir: Some(bundle_dir.clone()),
                allow_path_lookup: false,
            })
            .expect("discover bundled ForgeKit");

        let catalog = barq_forge::discover_forge_catalog(&bundle_dir);
        let temp_repo = tempfile::TempDir::new().expect("temp repo for CI-safe ForgeKit check");
        std::fs::create_dir_all(temp_repo.path().join(".forge")).expect("create .forge dir");
        let doctor = client
            .doctor(temp_repo.path())
            .await
            .expect("real forge doctor --json");
        let preflight = barq_forge::run_preflight_guard(&client, temp_repo.path()).await;

        let mut onboarding = barq_forge::detect_workspace_onboarding(temp_repo.path());
        onboarding.doctor = Some(doctor);

        let mut state = CockpitState::default();
        state.apply_forge_onboarding(&onboarding);
        state.forge_catalog = Some(ForgeCatalogSummary {
            skills_count: catalog.skills.len(),
            crew_count: catalog.crew.len(),
            guards_count: catalog.guards.len(),
            commands_count: catalog.commands.len(),
        });
        state.guard_results = vec![GuardStatusBadge {
            guard: preflight.guard.as_str().to_string(),
            verdict: preflight.verdict.label().to_string(),
            detail: preflight.detail,
        }];

        let summary = state.status_strip_summary();
        assert!(summary.skills_count > 0, "real bundled skills count > 0");
        assert!(summary.crew_count > 0, "real bundled crew count > 0");
        assert_ne!(
            summary.verify_label, "Pending",
            "doctor result must hydrate verify label"
        );
        assert_eq!(state.guard_results.len(), 1);
    }

    #[test]
    fn cockpit_risk_sorts_worktrees_and_hydrates_checkpoints_session_and_estimate() {
        let mut state = CockpitState::default();
        let json = r#"{
            "task_spent_usd": 0.25,
            "per_task_limit_usd": 5.0,
            "daily_spent_usd": 0.50,
            "daily_limit_usd": 25.0,
            "cache_hit_ratio": 0.82,
            "thinking_tokens": 1200,
            "pre_run_estimate_min_usd": 0.01,
            "pre_run_estimate_max_usd": 0.04,
            "persisted_session": {
                "session_id": "s-42",
                "mode": "plan",
                "active_goal": "Harden checkpoints",
                "last_checkpoint_id": "cp-2"
            },
            "checkpoints": [
                {
                    "thread_id": "s-42",
                    "id": "cp-2",
                    "branch_id": "main",
                    "label": "pre-turn",
                    "sha256_short": "abc123def456",
                    "created_at": "2026-12-19T15:00:00Z"
                }
            ],
            "worktrees": [
                {
                    "task_id": "wt-low",
                    "branch_name": "agent/low",
                    "port": 4001,
                    "verify_verdict": "PASS",
                    "lean_warning": false,
                    "changed_files": ["src/lib.rs"],
                    "action_state": "pending"
                },
                {
                    "task_id": "wt-med",
                    "branch_name": "agent/med",
                    "port": 4002,
                    "verify_verdict": "NOT_CONFIGURED",
                    "lean_warning": false,
                    "changed_files": ["src/a.rs"],
                    "action_state": "pending"
                },
                {
                    "task_id": "wt-high",
                    "branch_name": "agent/high",
                    "port": 4003,
                    "verify_verdict": "FAIL",
                    "lean_warning": false,
                    "changed_files": ["src/b.rs"],
                    "action_state": "pending"
                },
                {
                    "task_id": "wt-crit",
                    "branch_name": "agent/crit",
                    "port": 4004,
                    "verify_verdict": "PASS",
                    "lean_warning": false,
                    "changed_files": [".env.production"],
                    "action_state": "pending"
                }
            ]
        }"#;

        state
            .apply_daemon_json(json)
            .expect("snapshot json hydrates cleanly");
        assert_eq!(state.pre_run_estimate_min_usd, 0.01);
        assert_eq!(state.pre_run_estimate_max_usd, 0.04);
        assert_eq!(state.checkpoints.len(), 1);
        assert_eq!(
            state
                .persisted_session
                .as_ref()
                .map(|s| s.session_id.as_str()),
            Some("s-42")
        );

        let ordered: Vec<(WorktreeRiskTier, &str)> = state
            .sorted_worktrees_by_risk()
            .into_iter()
            .map(|(tier, card)| (tier, card.task_id.as_str()))
            .collect();
        assert_eq!(
            ordered,
            vec![
                (WorktreeRiskTier::Critical, "wt-crit"),
                (WorktreeRiskTier::High, "wt-high"),
                (WorktreeRiskTier::Medium, "wt-med"),
                (WorktreeRiskTier::Low, "wt-low"),
            ]
        );
        assert!(WorktreeRiskTier::Critical.requires_manual_review());
        assert!(WorktreeRiskTier::High.requires_manual_review());
        assert!(WorktreeRiskTier::Medium.requires_manual_review());
        assert!(!WorktreeRiskTier::Low.requires_manual_review());
    }
}
