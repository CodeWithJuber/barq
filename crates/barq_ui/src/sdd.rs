use gpui::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled, Window, div, px, rgb,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowMode {
    QuickEdit,
    SpecDriven,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SprintContractRole {
    Planner,
    Generator,
    Evaluator,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskComplexity {
    pub files_touched: usize,
    pub touches_public_api: bool,
    pub touches_schema_or_db: bool,
    pub touches_auth_or_security: bool,
}

/// Anti-ceremony guardrail: `< 3` files and zero schema/API/auth changes route to direct
/// Quick-Edit mode; larger or structural changes activate full EARS Spec-Driven mode.
pub fn select_workflow_mode(complexity: &TaskComplexity) -> WorkflowMode {
    if complexity.files_touched < 3
        && !complexity.touches_public_api
        && !complexity.touches_schema_or_db
        && !complexity.touches_auth_or_security
    {
        WorkflowMode::QuickEdit
    } else {
        WorkflowMode::SpecDriven
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EarsRequirement {
    pub id: String,
    pub when_condition: String,
    pub system_shall: String,
}

impl EarsRequirement {
    pub fn render(&self) -> String {
        format!(
            "- **{}:** WHEN {}, THE SYSTEM SHALL {}.",
            self.id, self.when_condition, self.system_shall
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SddTaskNode {
    pub id: String,
    pub title: String,
    pub depends_on: Vec<String>,
    pub completed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SddSpecDocument {
    pub feature_name: String,
    pub active_role: SprintContractRole,
    pub requirements: Vec<EarsRequirement>,
    pub non_goals: Vec<String>,
    pub design_interfaces: Vec<String>,
    pub tasks: Vec<SddTaskNode>,
}

impl SddSpecDocument {
    pub fn parallel_waves(&self) -> Vec<Vec<&SddTaskNode>> {
        let mut by_id: BTreeMap<&str, &SddTaskNode> = BTreeMap::new();
        for task in &self.tasks {
            by_id.insert(task.id.as_str(), task);
        }

        let mut scheduled: BTreeSet<&str> = BTreeSet::new();
        let mut waves = Vec::new();

        loop {
            let mut wave: Vec<&SddTaskNode> = self
                .tasks
                .iter()
                .filter(|task| !scheduled.contains(task.id.as_str()))
                .filter(|task| {
                    task.depends_on.iter().all(|dep| {
                        scheduled.contains(dep.as_str()) || !by_id.contains_key(dep.as_str())
                    })
                })
                .collect();

            if wave.is_empty() {
                break;
            }
            wave.sort_by(|left, right| left.id.cmp(&right.id));
            for task in &wave {
                scheduled.insert(task.id.as_str());
            }
            waves.push(wave);
        }

        waves
    }

    pub fn render_requirements_md(&self) -> String {
        let mut lines = vec![
            format!("# {} — Requirements", self.feature_name),
            String::new(),
            "## EARS Requirements".to_string(),
        ];
        for req in &self.requirements {
            lines.push(req.render());
        }
        lines.push(String::new());
        lines.push("## Non-Goals".to_string());
        for non_goal in &self.non_goals {
            lines.push(format!("- {non_goal}"));
        }
        lines.join("\n")
    }

    pub fn mark_task_completed(&mut self, task_id: &str) -> bool {
        if let Some(task) = self.tasks.iter_mut().find(|task| task.id == task_id) {
            task.completed = true;
            true
        } else {
            false
        }
    }

    pub fn toggle_task_completed(&mut self, task_id: &str) -> bool {
        if let Some(task) = self.tasks.iter_mut().find(|task| task.id == task_id) {
            task.completed = !task.completed;
            true
        } else {
            false
        }
    }

    pub fn render_design_md(&self) -> String {
        let role_label = match self.active_role {
            SprintContractRole::Planner => "planner",
            SprintContractRole::Generator => "generator",
            SprintContractRole::Evaluator => "evaluator",
        };
        let mut lines = vec![
            format!("# {} — Design", self.feature_name),
            format!("<!-- role: {role_label} -->"),
            String::new(),
            "## Interfaces & Blast Radius".to_string(),
        ];
        for iface in &self.design_interfaces {
            lines.push(format!("- {iface}"));
        }
        lines.join("\n")
    }

    pub fn render_tasks_md(&self) -> String {
        let mut lines = vec![format!("# {} — Parallel Task Waves", self.feature_name)];
        for (wave_idx, wave) in self.parallel_waves().iter().enumerate() {
            lines.push(String::new());
            lines.push(format!("## Wave {}", wave_idx + 1));
            for task in wave {
                let mark = if task.completed { "x" } else { " " };
                if task.depends_on.is_empty() {
                    lines.push(format!("- [{mark}] {}: {}", task.id, task.title));
                } else {
                    lines.push(format!(
                        "- [{mark}] {}: {} <!-- depends_on: {} -->",
                        task.id,
                        task.title,
                        task.depends_on.join(", ")
                    ));
                }
            }
        }
        lines.join("\n")
    }

    pub fn write_to_dir(&self, dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        fs::write(dir.join("requirements.md"), self.render_requirements_md())?;
        fs::write(dir.join("design.md"), self.render_design_md())?;
        fs::write(dir.join("tasks.md"), self.render_tasks_md())?;
        Ok(())
    }

    pub fn read_from_dir(dir: &Path) -> std::io::Result<Self> {
        let requirements_md = fs::read_to_string(dir.join("requirements.md"))?;
        let design_md = fs::read_to_string(dir.join("design.md"))?;
        let tasks_md = fs::read_to_string(dir.join("tasks.md"))?;

        let mut feature_name: Option<String> = None;
        let mut requirements = Vec::new();
        let mut non_goals = Vec::new();

        enum ReqSection {
            None,
            Ears,
            NonGoals,
        }
        let mut req_section = ReqSection::None;

        for raw_line in requirements_md.lines() {
            let line = raw_line.trim();
            if feature_name.is_none()
                && let Some(title) = line.strip_prefix("# ")
            {
                let name = title
                    .strip_suffix(" — Requirements")
                    .unwrap_or(title)
                    .trim();
                if !name.is_empty() {
                    feature_name = Some(name.to_string());
                }
            }
            if line == "## EARS Requirements" {
                req_section = ReqSection::Ears;
                continue;
            }
            if line == "## Non-Goals" {
                req_section = ReqSection::NonGoals;
                continue;
            }
            match req_section {
                ReqSection::Ears => {
                    if let Some(req) = parse_ears_requirement_line(line) {
                        requirements.push(req);
                    }
                }
                ReqSection::NonGoals => {
                    if let Some(item) = line.strip_prefix("- ") {
                        non_goals.push(item.trim().to_string());
                    }
                }
                ReqSection::None => {}
            }
        }

        let mut active_role = SprintContractRole::Planner;
        let mut design_interfaces = Vec::new();
        let mut in_interfaces = false;

        for raw_line in design_md.lines() {
            let line = raw_line.trim();
            if feature_name.is_none()
                && let Some(title) = line.strip_prefix("# ")
            {
                let name = title.strip_suffix(" — Design").unwrap_or(title).trim();
                if !name.is_empty() {
                    feature_name = Some(name.to_string());
                }
            }
            if let Some(role_comment) = line
                .strip_prefix("<!-- role:")
                .and_then(|rest| rest.strip_suffix("-->"))
            {
                active_role = match role_comment.trim() {
                    "generator" => SprintContractRole::Generator,
                    "evaluator" => SprintContractRole::Evaluator,
                    _ => SprintContractRole::Planner,
                };
                continue;
            }
            if line == "## Interfaces & Blast Radius" {
                in_interfaces = true;
                continue;
            }
            if line.starts_with("## ") {
                in_interfaces = false;
                continue;
            }
            if in_interfaces && let Some(item) = line.strip_prefix("- ") {
                design_interfaces.push(item.trim().to_string());
            }
        }

        let mut tasks = Vec::new();
        let mut previous_wave_ids: Vec<String> = Vec::new();
        let mut current_wave_ids: Vec<String> = Vec::new();

        for raw_line in tasks_md.lines() {
            let line = raw_line.trim();
            if feature_name.is_none()
                && let Some(title) = line.strip_prefix("# ")
            {
                let name = title
                    .strip_suffix(" — Parallel Task Waves")
                    .unwrap_or(title)
                    .trim();
                if !name.is_empty() {
                    feature_name = Some(name.to_string());
                }
            }
            if line.starts_with("## Wave ") {
                if !current_wave_ids.is_empty() {
                    previous_wave_ids = std::mem::take(&mut current_wave_ids);
                }
                continue;
            }

            let (completed, entry) = if let Some(rest) = line.strip_prefix("- [x] ") {
                (true, rest.trim())
            } else if let Some(rest) = line.strip_prefix("- [ ] ") {
                (false, rest.trim())
            } else {
                continue;
            };

            let (main_part, explicit_deps) =
                if let Some((before, comment_rest)) = entry.split_once("<!-- depends_on:") {
                    let deps_str = comment_rest.strip_suffix("-->").unwrap_or(comment_rest);
                    let deps = deps_str
                        .split(',')
                        .map(str::trim)
                        .filter(|dep| !dep.is_empty())
                        .map(str::to_string)
                        .collect::<Vec<_>>();
                    (before.trim(), Some(deps))
                } else {
                    (entry, None)
                };

            let (id, title) = main_part.split_once(": ").ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("malformed SDD task line: {line}"),
                )
            })?;
            let id = id.trim().to_string();
            let depends_on = explicit_deps.unwrap_or_else(|| previous_wave_ids.clone());
            current_wave_ids.push(id.clone());

            tasks.push(SddTaskNode {
                id,
                title: title.trim().to_string(),
                depends_on,
                completed,
            });
        }

        let feature_name = feature_name.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "missing feature heading in SDD markdown directory",
            )
        })?;

        Ok(Self {
            feature_name,
            active_role,
            requirements,
            non_goals,
            design_interfaces,
            tasks,
        })
    }
}

fn parse_ears_requirement_line(line: &str) -> Option<EarsRequirement> {
    let rest = line.strip_prefix("- **")?;
    let (id, body) = rest.split_once(":**")?;
    let body = body.trim().strip_prefix("WHEN ")?;
    let (when_condition, system_shall) = body.split_once(", THE SYSTEM SHALL ")?;
    let system_shall = system_shall.strip_suffix('.').unwrap_or(system_shall);
    Some(EarsRequirement {
        id: id.trim().to_string(),
        when_condition: when_condition.trim().to_string(),
        system_shall: system_shall.trim().to_string(),
    })
}

pub struct SddSpecPaneView {
    pub mode: WorkflowMode,
    pub spec: SddSpecDocument,
    pub spec_dir: Option<PathBuf>,
    pub last_io_status: Option<String>,
}

impl SddSpecPaneView {
    pub fn new(complexity: &TaskComplexity, spec: SddSpecDocument) -> Self {
        Self {
            mode: select_workflow_mode(complexity),
            spec,
            spec_dir: None,
            last_io_status: None,
        }
    }

    pub fn with_spec_dir(mut self, dir: PathBuf) -> Self {
        self.spec_dir = Some(dir);
        self
    }
}

impl Render for SddSpecPaneView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let wave_snapshots: Vec<Vec<(String, String, Vec<String>, bool)>> = self
            .spec
            .parallel_waves()
            .into_iter()
            .map(|wave| {
                wave.into_iter()
                    .map(|task| {
                        (
                            task.id.clone(),
                            task.title.clone(),
                            task.depends_on.clone(),
                            task.completed,
                        )
                    })
                    .collect()
            })
            .collect();
        let wave_count = wave_snapshots.len();

        let roles = [
            (SprintContractRole::Planner, "Planner", "sdd-role-planner"),
            (
                SprintContractRole::Generator,
                "Generator",
                "sdd-role-generator",
            ),
            (
                SprintContractRole::Evaluator,
                "Evaluator",
                "sdd-role-evaluator",
            ),
        ];

        let mut role_bar = div().flex().items_center().gap(px(6.0));
        for (role, label, id) in roles {
            let is_active = self.spec.active_role == role;
            let button_bg = if is_active {
                rgb(0x1f6feb)
            } else {
                rgb(0x21262d)
            };
            role_bar = role_bar.child(
                div()
                    .id(id)
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(4.0))
                    .bg(button_bg)
                    .text_color(rgb(0xe6edf3))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.spec.active_role = role;
                        cx.notify();
                    }))
                    .child(label),
            );
        }

        let mut root = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .bg(rgb(0x16181d))
            .text_color(rgb(0xe6edf3))
            .child(format!(
                "SDD Pane: {} | Mode: {:?} | Role: {:?}",
                self.spec.feature_name, self.mode, self.spec.active_role
            ))
            .child(role_bar)
            .child(format!(
                "Requirements: {} | Non-Goals: {} | Parallel Waves: {}",
                self.spec.requirements.len(),
                self.spec.non_goals.len(),
                wave_count
            ));

        if let Some(directory) = self.spec_dir.clone() {
            let save_directory = directory.clone();
            let reload_directory = directory.clone();
            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .p(px(8.0))
                    .rounded(px(6.0))
                    .bg(rgb(0x1f242c))
                    .child(format!("Spec Directory: {}", directory.display()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id("sdd-save-spec")
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0x2ea043))
                                    .text_color(rgb(0xffffff))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        match this.spec.write_to_dir(&save_directory) {
                                            Ok(()) => {
                                                this.last_io_status = Some(format!(
                                                    "Saved SDD spec to {}",
                                                    save_directory.display()
                                                ));
                                            }
                                            Err(error) => {
                                                this.last_io_status =
                                                    Some(format!("Save error: {error}"));
                                            }
                                        }
                                        cx.notify();
                                    }))
                                    .child("Save"),
                            )
                            .child(
                                div()
                                    .id("sdd-reload-spec")
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(0x1f6feb))
                                    .text_color(rgb(0xffffff))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        match SddSpecDocument::read_from_dir(&reload_directory) {
                                            Ok(reloaded) => {
                                                this.spec = reloaded;
                                                this.last_io_status = Some(format!(
                                                    "Reloaded SDD spec from {}",
                                                    reload_directory.display()
                                                ));
                                            }
                                            Err(error) => {
                                                this.last_io_status =
                                                    Some(format!("Reload error: {error}"));
                                            }
                                        }
                                        cx.notify();
                                    }))
                                    .child("Reload"),
                            ),
                    ),
            );
        }

        if let Some(status) = &self.last_io_status {
            let is_error = status.starts_with("Save error:") || status.starts_with("Reload error:");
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
                    .child(status.clone()),
            );
        }

        let mut requirements_section = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(8.0))
            .rounded(px(6.0))
            .bg(rgb(0x1f242c))
            .child("EARS Requirements");
        for requirement in &self.spec.requirements {
            requirements_section = requirements_section.child(
                div()
                    .p(px(6.0))
                    .rounded(px(4.0))
                    .bg(rgb(0x16181d))
                    .child(format!(
                        "{}: WHEN {}, THE SYSTEM SHALL {}.",
                        requirement.id, requirement.when_condition, requirement.system_shall
                    )),
            );
        }
        root = root.child(requirements_section);

        let mut non_goals_section = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(8.0))
            .rounded(px(6.0))
            .bg(rgb(0x1f242c))
            .child("Non-Goals");
        for non_goal in &self.spec.non_goals {
            non_goals_section = non_goals_section.child(
                div()
                    .text_color(rgb(0x8b949e))
                    .child(format!("• {non_goal}")),
            );
        }
        root = root.child(non_goals_section);

        let mut interfaces_section = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(8.0))
            .rounded(px(6.0))
            .bg(rgb(0x1f242c))
            .child("Design Interfaces");
        for design_interface in &self.spec.design_interfaces {
            interfaces_section = interfaces_section.child(
                div()
                    .text_color(rgb(0x8b949e))
                    .child(format!("• {design_interface}")),
            );
        }
        root = root.child(interfaces_section);

        let mut waves_section = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(6.0))
            .bg(rgb(0x1f242c))
            .child("Parallel Task Waves");
        let mut task_toggle_index = 0_usize;
        for (wave_index, wave) in wave_snapshots.into_iter().enumerate() {
            let mut wave_box = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(6.0))
                .rounded(px(4.0))
                .bg(rgb(0x16181d))
                .child(format!("Wave {}", wave_index + 1));

            for (task_id, title, depends_on, completed) in wave {
                let checkbox_label = if completed { "[x]" } else { "[ ]" };
                let task_label = if depends_on.is_empty() {
                    format!("{checkbox_label} {task_id}: {title}")
                } else {
                    format!(
                        "{checkbox_label} {task_id}: {title} (depends on: {})",
                        depends_on.join(", ")
                    )
                };
                let task_id_for_toggle = task_id;
                wave_box = wave_box.child(
                    div()
                        .id(("sdd-task-toggle", task_toggle_index))
                        .px(px(6.0))
                        .py(px(4.0))
                        .rounded(px(4.0))
                        .bg(rgb(0x21262d))
                        .text_color(if completed {
                            rgb(0x3fb950)
                        } else {
                            rgb(0xe6edf3)
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.spec.toggle_task_completed(&task_id_for_toggle);
                            cx.notify();
                        }))
                        .child(task_label),
                );
                task_toggle_index += 1;
            }
            waves_section = waves_section.child(wave_box);
        }
        root = root.child(waves_section);

        root
    }
}
