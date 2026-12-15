use gpui::{AppContext as _, BorrowAppContext as _};

pub mod badges;
pub mod cockpit;
pub mod daemon_client;
pub mod sdd;

pub use badges::{BadgeVerifyVerdict, GovernanceBadgeView};
pub use cockpit::{
    AgentRunState, BarqCockpitView, CockpitDaemonSnapshot, CockpitState, ConflictQueueItem,
    ConflictResolution, ExternalControlGate, SpendCacheMeter, WorktreeActionState, WorktreeCard,
};
pub use daemon_client::BarqDaemonClient;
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
        cx.new(|_| BarqCockpitView::new(cockpit_state))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::TempDir;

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
}
