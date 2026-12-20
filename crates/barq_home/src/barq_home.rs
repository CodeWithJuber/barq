//! Shared Barq status surfaces: the welcome launchpad, the Mizan panel empty state and the
//! status bar all read the same pure view-model so they never disagree about Mizan or ForgeKit.

use barq_ui::CockpitState;
use gpui::{Action, App, ClickEvent, Window};
use ui::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Ok,
    Warn,
    Bad,
    Unknown,
}

impl Health {
    fn color(self) -> Color {
        match self {
            Self::Ok => Color::Success,
            Self::Warn => Color::Warning,
            Self::Bad => Color::Error,
            Self::Unknown => Color::Muted,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeAction {
    OpenMizanSettings,
    OpenForgeKitSettings,
    OpenAgentPanel,
    OpenCockpit,
    RunForgeDoctor,
    OpenProject,
    RetryMizanProbe,
}

impl HomeAction {
    fn boxed(self) -> Box<dyn Action> {
        match self {
            Self::OpenMizanSettings | Self::OpenForgeKitSettings => {
                Box::new(zed_actions::OpenSettings)
            }
            Self::OpenAgentPanel => Box::new(zed_actions::assistant::ToggleFocus),
            Self::OpenCockpit => Box::new(barq_ui::ToggleBarqCockpit),
            Self::RunForgeDoctor => Box::new(barq_ui::ForgeDoctor),
            Self::OpenProject => Box::new(zed_actions::OpenRecent::default()),
            Self::RetryMizanProbe => unreachable!("handled by dispatch, not an action"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StatusRow {
    pub label: &'static str,
    pub headline: String,
    pub detail: Option<String>,
    pub health: Health,
    pub action: Option<(&'static str, HomeAction)>,
}

/// Host only: never show userinfo, path or query, which can carry credentials.
fn host_of(url: &str) -> &str {
    let rest = url
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    authority.rsplit('@').next().unwrap_or(authority)
}

pub fn mizan_row(state: &CockpitState) -> StatusRow {
    let host = host_of(&state.mizan_server_url).to_string();
    let (headline, health, action) = if !state.mizan_enabled {
        (
            "Disabled in settings".to_string(),
            Health::Warn,
            Some(("Enable", HomeAction::OpenMizanSettings)),
        )
    } else if state.mizan_key_present == Some(false) {
        (
            "No API key in Keychain".to_string(),
            Health::Bad,
            Some(("Fix", HomeAction::OpenMizanSettings)),
        )
    } else if state.mizan_reachable == Some(false) {
        (
            "Server unreachable".to_string(),
            Health::Bad,
            Some(("Settings", HomeAction::OpenMizanSettings)),
        )
    } else if state.mizan_key_present == Some(true) && state.mizan_reachable == Some(true) {
        (
            format!("Server reachable, key set · mode {}", state.mizan_mode),
            Health::Ok,
            Some(("Open", HomeAction::OpenAgentPanel)),
        )
    } else if state.mizan_key_present.is_none()
        && state.mizan_reachable.is_none()
        && state
            .mizan_health_status
            .as_deref()
            .is_some_and(|status| status.starts_with("Error"))
    {
        // A failed probe (for example a Keychain prompt that timed out) must not look like "still loading".
        (
            "Couldn't check connection".to_string(),
            Health::Warn,
            Some(("Retry", HomeAction::RetryMizanProbe)),
        )
    } else {
        ("Checking connection…".to_string(), Health::Unknown, None)
    };
    let detail = match state.mizan_key_present {
        Some(false) => Some(
            "Store the key in Keychain: service \"barq\", account \"mizan_api_key\".".to_string(),
        ),
        _ => Some(host),
    };
    StatusRow {
        label: "Mizan AI",
        headline,
        detail,
        health,
        action,
    }
}

pub fn forge_row(state: &CockpitState, has_project: bool) -> StatusRow {
    let summary = state.status_strip_summary();
    let counts = |summary: &barq_ui::BarqStripSummary| {
        format!(
            "{} skills · {} crew",
            summary.skills_count, summary.crew_count
        )
    };
    let onboarding = state.forge_onboarding.as_ref();
    let (headline, health, action) = if summary.guards_blocked > 0 {
        (
            format!("{} guard(s) blocking", summary.guards_blocked),
            Health::Bad,
            Some(("Review", HomeAction::OpenCockpit)),
        )
    } else if !has_project {
        ("Open a project to check".to_string(), Health::Unknown, None)
    } else {
        match onboarding {
            Some(card) if card.overall_ok == Some(true) => (
                "Healthy".to_string(),
                Health::Ok,
                Some(("Cockpit", HomeAction::OpenCockpit)),
            ),
            Some(card) if card.overall_ok == Some(false) => (
                "Doctor found issues".to_string(),
                Health::Bad,
                Some(("Doctor", HomeAction::RunForgeDoctor)),
            ),
            Some(card) if !card.forge_dir_present => (
                "Not set up in this project".to_string(),
                Health::Warn,
                Some(("Doctor", HomeAction::RunForgeDoctor)),
            ),
            _ => (
                "Run Doctor to check health".to_string(),
                Health::Unknown,
                Some(("Doctor", HomeAction::RunForgeDoctor)),
            ),
        }
    };
    StatusRow {
        label: "ForgeKit",
        headline,
        detail: Some(
            match onboarding
                .and_then(|card| card.forgekit_version.clone())
                .or_else(barq_forge::bundled_forgekit_version)
            {
                Some(version) => format!("v{version} · {}", counts(&summary)),
                None => counts(&summary),
            },
        ),
        health,
        action,
    }
}

pub fn spend_row(state: &CockpitState) -> StatusRow {
    let meter = &state.meter;
    let ratio =
        barq_ui::budget_utilization_ratio(meter.task_spent_usd, meter.per_task_limit_usd).max(
            barq_ui::budget_utilization_ratio(meter.daily_spent_usd, meter.daily_limit_usd),
        );
    let health = if ratio >= 1.0 {
        Health::Bad
    } else if ratio >= f64::from(meter.alert_percent) / 100.0 {
        Health::Warn
    } else {
        Health::Ok
    };
    StatusRow {
        label: "Budget cap",
        headline: format!(
            "${:.2} of ${:.2} this task",
            meter.task_spent_usd, meter.per_task_limit_usd
        ),
        detail: Some(format!(
            "${:.2} of ${:.2} today · agents stop at the cap",
            meter.daily_spent_usd, meter.daily_limit_usd
        )),
        health,
        action: Some(("Cockpit", HomeAction::OpenCockpit)),
    }
}

pub fn status_rows(state: &CockpitState, has_project: bool) -> Vec<StatusRow> {
    vec![
        mizan_row(state),
        forge_row(state, has_project),
        spend_row(state),
    ]
}

#[derive(Debug, Clone, PartialEq)]
pub struct FirstStep {
    pub title: &'static str,
    pub done: bool,
    pub action: Option<(&'static str, HomeAction)>,
}

pub fn first_steps(state: &CockpitState, has_project: bool) -> Vec<FirstStep> {
    let forge_ok = state
        .forge_onboarding
        .as_ref()
        .is_some_and(|card| card.overall_ok == Some(true));
    vec![
        FirstStep {
            title: "Connect Mizan: add your API key to Keychain",
            done: state.mizan_key_present == Some(true) && state.mizan_reachable == Some(true),
            action: Some(("Mizan settings", HomeAction::OpenMizanSettings)),
        },
        FirstStep {
            title: "Open a project folder",
            done: has_project,
            action: Some(("Recent projects", HomeAction::OpenProject)),
        },
        FirstStep {
            title: "Run ForgeKit Doctor to verify the setup",
            done: forge_ok,
            action: Some(("Run Doctor", HomeAction::RunForgeDoctor)),
        },
        FirstStep {
            title: "Ask Mizan for a plan first, then let it edit",
            done: false,
            action: Some(("Open Mizan", HomeAction::OpenAgentPanel)),
        },
    ]
}

/// Shown wherever ForgeKit is surfaced so its commands are discoverable without docs.
pub const FORGE_PALETTE_HINT: &str = "ForgeKit commands: open the command palette (cmd-shift-p) and type \"barq\" for doctor, verify, preflight and the cockpit.";

/// Starter prompts for the empty Mizan panel. They steer toward reviewable, verified work.
pub const SUGGESTED_TASKS: [&str; 4] = [
    "Explain how this project is structured and where to start.",
    "Plan a fix for the failing tests, but do not edit anything yet.",
    "Review my uncommitted changes and list risks, highest first.",
    "Find unused code and propose a safe cleanup plan.",
];

fn dispatch(action: HomeAction) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    move |_, window, cx| match action {
        HomeAction::RetryMizanProbe => barq_ui::refresh_mizan_status(cx),
        other => window.dispatch_action(other.boxed(), cx),
    }
}

fn status_dot(health: Health) -> impl IntoElement {
    Icon::new(IconName::Circle)
        .size(IconSize::XSmall)
        .color(health.color())
}

fn render_status_row(id_prefix: &'static str, index: usize, row: StatusRow) -> impl IntoElement {
    h_flex()
        .w_full()
        .gap_2()
        .py_1()
        .justify_between()
        .child(
            h_flex()
                .min_w_0()
                .gap_2()
                .child(status_dot(row.health))
                .child(
                    v_flex()
                        .min_w_0()
                        .child(
                            h_flex()
                                .gap_1p5()
                                .child(Label::new(row.label).size(LabelSize::Small))
                                .child(
                                    Label::new(row.headline)
                                        .size(LabelSize::Small)
                                        .color(row.health.color()),
                                ),
                        )
                        .children(row.detail.map(|detail| {
                            Label::new(detail)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .truncate()
                        })),
                ),
        )
        .children(row.action.map(|(text, action)| {
            Button::new(SharedString::from(format!("{id_prefix}-row-{index}")), text)
                .label_size(LabelSize::XSmall)
                .style(ButtonStyle::Subtle)
                .on_click(dispatch(action))
        }))
}

fn mode_detail(mode: &str) -> &'static str {
    match mode {
        "plan" => "Read-only: Mizan plans, nothing is edited.",
        "ask" => "Mizan asks before every edit or command.",
        "auto_edits" => "Edits files on its own, asks before commands.",
        "auto" => "Edits and runs commands inside the sandbox.",
        _ => "Custom mode.",
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Proof rows for the Mizan panel: permission mode, guards, Sakk/Isnad receipt, next-task cost.
pub fn proof_rows(state: &CockpitState) -> Vec<StatusRow> {
    let blocked = state.status_strip_summary().guards_blocked;
    let guards = if blocked > 0 {
        (
            format!("{blocked} blocked"),
            Health::Bad,
            "Open the cockpit to see which guard stopped the task.".to_string(),
        )
    } else if !state.guard_policy.loosened_hard_guards().is_empty() {
        let loosened = state.guard_policy.loosened_hard_guards();
        (
            format!("{} hard guard(s) turned down", loosened.len()),
            Health::Warn,
            format!("Weakened in settings: {}.", loosened.join(", ")),
        )
    } else if state.guard_results.is_empty() {
        (
            "No guard run yet".to_string(),
            Health::Unknown,
            "ForgeKit guards check each task before it counts as done.".to_string(),
        )
    } else {
        (
            format!("{} passed", state.guard_results.len()),
            Health::Ok,
            "Latest task cleared every guard.".to_string(),
        )
    };
    let attestation = match state
        .mizan_attestation
        .as_ref()
        .filter(|badge| !badge.is_empty())
    {
        Some(badge) => {
            let receipt = badge.sakk_receipt.as_ref();
            let verified = receipt.and_then(|receipt| receipt.verified);
            let headline = receipt
                .map(|receipt| format!("Sakk {}", short_id(&receipt.receipt_id)))
                .unwrap_or_else(|| "No Sakk receipt".to_string());
            let health = match verified {
                Some(true) => Health::Ok,
                Some(false) => Health::Bad,
                None => Health::Unknown,
            };
            let grade = badge.isnad_grade.as_deref().unwrap_or("not graded");
            (headline, health, format!("Isnad grade: {grade}"))
        }
        None => (
            "No receipt yet".to_string(),
            Health::Unknown,
            "Verified tasks get a signed Sakk receipt and an Isnad grade.".to_string(),
        ),
    };
    let mut rows = vec![
        StatusRow {
            label: "Mode",
            headline: state.mizan_mode.clone(),
            detail: Some(mode_detail(&state.mizan_mode).to_string()),
            health: Health::Ok,
            action: Some(("Change", HomeAction::OpenMizanSettings)),
        },
        StatusRow {
            label: "Guards",
            headline: guards.0,
            detail: Some(guards.2),
            health: guards.1,
            action: Some(("Cockpit", HomeAction::OpenCockpit)),
        },
        StatusRow {
            label: "Sakk · Isnad",
            headline: attestation.0,
            detail: Some(attestation.2),
            health: attestation.1,
            action: None,
        },
    ];
    if state.pre_run_estimate_max_usd > 0.0 {
        rows.push(StatusRow {
            label: "Last estimate",
            headline: format!(
                "${:.2}–${:.2}",
                state.pre_run_estimate_min_usd, state.pre_run_estimate_max_usd
            ),
            detail: Some("Projected cost shown before the task ran.".to_string()),
            health: Health::Ok,
            action: None,
        });
    }
    rows
}

/// Empty Mizan panel: live status, proof rows and one-click starter tasks. `on_task` receives the
/// chosen prompt so the caller can put it in its own composer.
pub fn render_agent_empty_state<OnTask>(
    state: &CockpitState,
    has_project: bool,
    on_task: OnTask,
) -> impl IntoElement + use<OnTask>
where
    OnTask: Fn(&'static str, &mut Window, &mut App) + Clone + 'static,
{
    let rows: Vec<_> = status_rows(state, has_project)
        .into_iter()
        .chain(proof_rows(state))
        .enumerate()
        .map(|(index, row)| render_status_row("agent-empty", index, row))
        .collect();
    let tasks = SUGGESTED_TASKS
        .into_iter()
        .enumerate()
        .map(move |(index, task)| {
            let on_task = on_task.clone();
            Button::new(
                SharedString::from(format!("agent-empty-task-{index}")),
                task,
            )
            .full_width()
            .style(ButtonStyle::Subtle)
            .label_size(LabelSize::Small)
            .on_click(move |_, window, cx| on_task(task, window, cx))
        });
    v_flex()
        .id("agent-empty-state")
        .size_full()
        .p_4()
        .gap_3()
        .overflow_y_scroll()
        .child(Headline::new("Mizan AI").size(HeadlineSize::Small))
        .child(
            Label::new("Verified agent work: every task is risk-sorted, capped and signed.")
                .size(LabelSize::Small)
                .color(Color::Muted),
        )
        .child(v_flex().w_full().children(rows))
        .child(
            Label::new("Try one of these")
                .size(LabelSize::Small)
                .color(Color::Muted),
        )
        .child(v_flex().w_full().gap_1().children(tasks))
        .child(
            Label::new(FORGE_PALETTE_HINT)
                .size(LabelSize::XSmall)
                .color(Color::Muted),
        )
}

/// Mizan, ForgeKit and budget status as three compact rows.
pub fn render_status_card(
    id_prefix: &'static str,
    state: &CockpitState,
    has_project: bool,
) -> impl IntoElement {
    v_flex().w_full().children(
        status_rows(state, has_project)
            .into_iter()
            .enumerate()
            .map(|(index, row)| render_status_row(id_prefix, index, row)),
    )
}

/// Checklist that turns an empty IDE into the next concrete action.
pub fn render_first_steps(
    id_prefix: &'static str,
    state: &CockpitState,
    has_project: bool,
) -> impl IntoElement {
    v_flex().w_full().gap_0p5().children(
        first_steps(state, has_project)
            .into_iter()
            .enumerate()
            .map(|(index, step)| {
                h_flex()
                    .w_full()
                    .gap_2()
                    .py_0p5()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Icon::new(if step.done {
                                    IconName::Check
                                } else {
                                    IconName::Circle
                                })
                                .size(IconSize::XSmall)
                                .color(if step.done {
                                    Color::Success
                                } else {
                                    Color::Muted
                                }),
                            )
                            .child(Label::new(step.title).size(LabelSize::Small).color(
                                if step.done {
                                    Color::Muted
                                } else {
                                    Color::Default
                                },
                            )),
                    )
                    .children(step.action.filter(|_| !step.done).map(|(text, action)| {
                        Button::new(
                            SharedString::from(format!("{id_prefix}-step-{index}")),
                            text,
                        )
                        .label_size(LabelSize::XSmall)
                        .style(ButtonStyle::Subtle)
                        .on_click(dispatch(action))
                    }))
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_state() -> CockpitState {
        CockpitState {
            mizan_key_present: Some(true),
            mizan_reachable: Some(true),
            ..CockpitState::default()
        }
    }

    #[test]
    fn failed_probe_offers_retry_instead_of_checking_forever() {
        let mut state = CockpitState::default();
        state.apply_mizan_status(Err("barq-daemon timed out after 5000ms".to_string()));
        let row = mizan_row(&state);
        assert_eq!(row.headline, "Couldn't check connection");
        assert_eq!(
            row.action.map(|(_, action)| action),
            Some(HomeAction::RetryMizanProbe)
        );

        assert_eq!(
            mizan_row(&CockpitState::default()).headline,
            "Checking connection…"
        );
    }

    #[test]
    fn host_of_drops_userinfo_path_and_query() {
        assert_eq!(
            host_of("https://user:tok@mizan.example.com/p?k=v"),
            "mizan.example.com"
        );
        assert_eq!(host_of("http://localhost:8080/"), "localhost:8080");
    }

    #[test]
    fn proof_rows_start_unknown_then_surface_blocked_guards() {
        let rows = proof_rows(&ready_state());
        assert_eq!(rows[0].headline, "ask");
        assert_eq!(rows[1].health, Health::Unknown);
        assert_eq!(rows[2].headline, "No receipt yet");

        let mut state = ready_state();
        state.guard_results.push(barq_ui::GuardStatusBadge {
            guard: "secrets".into(),
            verdict: "block".into(),
            detail: "key in diff".into(),
        });
        let guards = &proof_rows(&state)[1];
        assert_eq!(guards.headline, "1 blocked");
        assert_eq!(guards.health, Health::Bad);
    }

    #[test]
    fn turning_a_hard_guard_down_is_shown_on_the_guard_row() {
        let registry = barq_forge::GuardRegistry::from_hooks_json(
            r#"{"hooks":{"PreToolUse":[{"hooks":[{"args":["r.mjs","--event","PreToolUse","protect-paths.sh"]}]}]}}"#,
        )
        .expect("registry");
        let user = [("protect-paths".to_string(), barq_forge::GuardMode::Off)].into();
        let mut state = ready_state();
        state.guard_policy = barq_forge::GuardPolicy::resolve(&registry, &user, None);
        let guards = &proof_rows(&state)[1];
        assert_eq!(guards.headline, "1 hard guard(s) turned down");
        assert_eq!(guards.health, Health::Warn);
    }

    #[test]
    fn mizan_row_reports_each_failure_mode_with_a_fix_action() {
        let mut state = CockpitState::default();
        assert_eq!(mizan_row(&state).health, Health::Unknown);

        state.mizan_key_present = Some(false);
        let missing_key = mizan_row(&state);
        assert_eq!(missing_key.health, Health::Bad);
        assert_eq!(missing_key.headline, "No API key in Keychain");
        assert!(
            missing_key
                .detail
                .is_some_and(|d| d.contains("mizan_api_key"))
        );

        state.mizan_key_present = Some(true);
        state.mizan_reachable = Some(false);
        assert_eq!(mizan_row(&state).headline, "Server unreachable");

        state.mizan_enabled = false;
        assert_eq!(mizan_row(&state).headline, "Disabled in settings");
        assert_eq!(mizan_row(&ready_state()).health, Health::Ok);
    }

    #[test]
    fn mizan_row_connected_shows_mode_and_host_only() {
        let row = mizan_row(&ready_state());
        assert_eq!(row.headline, "Server reachable, key set · mode ask");
        assert_eq!(row.detail.as_deref(), Some("mizan.jubershaikh.com"));
    }

    #[test]
    fn spend_row_escalates_near_and_over_budget() {
        let mut state = CockpitState::default();
        state.meter.per_task_limit_usd = 10.0;
        state.meter.daily_limit_usd = 100.0;
        state.meter.task_spent_usd = 2.0;
        assert_eq!(spend_row(&state).health, Health::Ok);
        state.meter.task_spent_usd = 8.5;
        assert_eq!(spend_row(&state).health, Health::Warn);
        state.meter.task_spent_usd = 10.0;
        assert_eq!(spend_row(&state).health, Health::Bad);
    }

    #[test]
    fn spend_row_warns_at_the_configured_alert_percent() {
        let mut state = CockpitState::default();
        state.meter.per_task_limit_usd = 10.0;
        state.meter.daily_limit_usd = 100.0;
        state.meter.task_spent_usd = 6.0;
        assert_eq!(
            spend_row(&state).health,
            Health::Ok,
            "60% is below the 80% default"
        );
        state.meter.alert_percent = 50;
        assert_eq!(spend_row(&state).health, Health::Warn);
    }

    #[test]
    fn spend_row_default_caps_read_five_and_twenty_five() {
        let row = spend_row(&CockpitState::default());
        assert_eq!(row.headline, "$0.00 of $5.00 this task");
        assert_eq!(
            row.detail.as_deref(),
            Some("$0.00 of $25.00 today · agents stop at the cap")
        );
    }

    #[test]
    fn forge_row_needs_a_project_before_claiming_health() {
        let state = CockpitState::default();
        assert_eq!(forge_row(&state, false).health, Health::Unknown);
        assert!(forge_row(&state, true).action.is_some());
    }

    #[test]
    fn forge_row_shows_the_doctor_version_then_the_bundle_version_and_never_a_made_up_one() {
        let mut state = CockpitState::default();
        assert_eq!(forge_row(&state, true).label, "ForgeKit");

        state.forge_onboarding = Some(barq_ui::ForgeOnboardingCardState {
            forgekit_version: Some("9.9.9".to_string()),
            ..Default::default()
        });
        let known = forge_row(&state, true).detail.expect("detail");
        assert!(known.starts_with("v9.9.9 · "), "{known}");

        // No doctor report yet (fresh profile, no `.forge/`): the bundle's own VERSION is shown.
        let bundled = barq_forge::bundled_forgekit_version()
            .expect("the bundled ForgeKit resolves from the source tree");
        state.forge_onboarding = Some(barq_ui::ForgeOnboardingCardState::default());
        let fallback = forge_row(&state, true).detail.expect("detail");
        assert!(
            fallback.starts_with(&format!("v{bundled} · ")),
            "{fallback}"
        );
        assert!(!fallback.contains("9.9.9"));
    }

    #[test]
    fn first_steps_complete_as_setup_progresses() {
        let state = ready_state();
        let steps = first_steps(&state, true);
        assert!(steps[0].done && steps[1].done);
        assert!(!steps[2].done && !steps[3].done);
        let fresh = first_steps(&CockpitState::default(), false);
        assert!(fresh.iter().all(|step| !step.done));
    }
}
