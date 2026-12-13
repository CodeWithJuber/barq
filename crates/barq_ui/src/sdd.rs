use gpui::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled, Window, div, px, rgb,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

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
}

impl SddSpecPaneView {
    pub fn new(complexity: &TaskComplexity, spec: SddSpecDocument) -> Self {
        Self {
            mode: select_workflow_mode(complexity),
            spec,
        }
    }
}

impl Render for SddSpecPaneView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let waves = self.spec.parallel_waves().len();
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

        div()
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
                waves
            ))
    }
}
