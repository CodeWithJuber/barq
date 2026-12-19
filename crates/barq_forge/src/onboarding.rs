use crate::client::{ForgeClient, ForgeDoctorReport};
use crate::error::ForgeError;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForgeOnboardingStatus {
    pub repo_root: PathBuf,
    pub forge_dir_present: bool,
    pub agents_md_present: bool,
    pub claude_md_present: bool,
    pub shadow_warnings: Vec<String>,
    pub consent_required: bool,
    pub doctor: Option<ForgeDoctorReport>,
}

/// Inspects a repository strictly read-only on workspace open to detect `.forge/`
/// and any `AGENTS.md` / `CLAUDE.md` precedence shadowing without writing any files.
pub fn detect_workspace_onboarding(repo_root: &Path) -> ForgeOnboardingStatus {
    let forge_dir_present = repo_root.join(".forge").is_dir();
    let agents_md_present = repo_root.join("AGENTS.md").is_file();
    let claude_md_present = repo_root.join("CLAUDE.md").is_file()
        || repo_root.join(".claude").join("CLAUDE.md").is_file();

    let mut shadow_warnings = Vec::new();
    let canonical_root =
        std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());

    if let Some(mut ancestor) = canonical_root.parent() {
        loop {
            let candidate = ancestor.join("AGENTS.md");
            if candidate.is_file() {
                if agents_md_present {
                    shadow_warnings.push(format!(
                        "Workspace AGENTS.md coexists with ancestor instructions at '{}' (check precedence)",
                        candidate.display()
                    ));
                } else {
                    shadow_warnings.push(format!(
                        "Ancestor AGENTS.md at '{}' applies without a workspace-local AGENTS.md override",
                        candidate.display()
                    ));
                }
            }
            let Some(next) = ancestor.parent() else {
                break;
            };
            ancestor = next;
        }
    }

    if !agents_md_present && claude_md_present {
        shadow_warnings.push(
            "CLAUDE.md is present without AGENTS.md; run ForgeKit sync after onboarding to unify agent instructions."
                .to_string(),
        );
    } else if agents_md_present && claude_md_present && !forge_dir_present {
        shadow_warnings.push(
            "Both AGENTS.md and CLAUDE.md exist without .forge/ management; rule drift is possible."
                .to_string(),
        );
    }

    ForgeOnboardingStatus {
        repo_root: repo_root.to_path_buf(),
        forge_dir_present,
        agents_md_present,
        claude_md_present,
        shadow_warnings,
        consent_required: !forge_dir_present,
        doctor: None,
    }
}

/// Applies ForgeKit `init` + `sync` + `doctor --json` ONLY after explicit user consent.
pub async fn apply_consented_onboarding(
    client: &ForgeClient,
    repo_root: &Path,
) -> Result<ForgeOnboardingStatus, ForgeError> {
    let init_report = client.init_and_sync(repo_root).await?;
    let mut status = detect_workspace_onboarding(repo_root);
    status.doctor = Some(init_report.doctor);
    Ok(status)
}
