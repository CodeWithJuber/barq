use crate::client::ForgeClient;
use crate::guard_policy::{GuardMode, GuardPolicy, disabled_result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GuardKind {
    Preflight,
    Substrate,
    Impact,
    SecretScan,
    ProtectPaths,
    DoomLoop,
    PrecommitGate,
    VerifyOnDone,
}

impl GuardKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preflight => "preflight",
            Self::Substrate => "substrate",
            Self::Impact => "impact",
            Self::SecretScan => "secret_scan",
            Self::ProtectPaths => "protect_paths",
            Self::DoomLoop => "doom_loop",
            Self::PrecommitGate => "precommit_gate",
            Self::VerifyOnDone => "verify_on_done",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum GuardVerdict {
    Allow,
    Warn {
        reason: String,
    },
    Block {
        reason: String,
    },
    /// The user turned this guard off; reported so the gap stays visible.
    Disabled {
        reason: String,
    },
}

impl GuardVerdict {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Warn { .. } => "warn",
            Self::Block { .. } => "block",
            Self::Disabled { .. } => "disabled",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GuardCheckResult {
    pub guard: GuardKind,
    pub verdict: GuardVerdict,
    pub detail: String,
}

impl GuardCheckResult {
    pub fn is_blocked(&self) -> bool {
        matches!(self.verdict, GuardVerdict::Block { .. })
    }
}

#[derive(Debug, Clone)]
pub struct DoomLoopTracker {
    last_error: Option<String>,
    consecutive_hits: u32,
    strike_limit: u32,
}

impl Default for DoomLoopTracker {
    fn default() -> Self {
        Self::new(3)
    }
}

impl DoomLoopTracker {
    pub fn new(strike_limit: u32) -> Self {
        Self {
            last_error: None,
            consecutive_hits: 0,
            strike_limit: strike_limit.max(1),
        }
    }

    pub fn consecutive_hits(&self) -> u32 {
        self.consecutive_hits
    }

    pub fn reset(&mut self) {
        self.last_error = None;
        self.consecutive_hits = 0;
    }

    pub fn record_error(&mut self, error_signature: &str) -> GuardCheckResult {
        let normalized = error_signature.trim();
        if normalized.is_empty() {
            return GuardCheckResult {
                guard: GuardKind::DoomLoop,
                verdict: GuardVerdict::Allow,
                detail: "no error recorded".to_string(),
            };
        }

        if self.last_error.as_deref() == Some(normalized) {
            self.consecutive_hits += 1;
        } else {
            self.last_error = Some(normalized.to_string());
            self.consecutive_hits = 1;
        }

        if self.consecutive_hits >= self.strike_limit {
            GuardCheckResult {
                guard: GuardKind::DoomLoop,
                verdict: GuardVerdict::Block {
                    reason: format!(
                        "doom-loop breaker tripped: same error repeated {} times (limit {})",
                        self.consecutive_hits, self.strike_limit
                    ),
                },
                detail: normalized.to_string(),
            }
        } else {
            GuardCheckResult {
                guard: GuardKind::DoomLoop,
                verdict: GuardVerdict::Allow,
                detail: format!("strike {}/{}", self.consecutive_hits, self.strike_limit),
            }
        }
    }
}

/// Scans text for secret/credential patterns without ever echoing the matched secret value.
pub fn run_secret_scan(content: &str, file_label: &str) -> GuardCheckResult {
    let fixed_markers = [
        ("private_key_pem", "-----BEGIN "),
        ("anthropic_api_key", "sk-ant-"),
        ("openai_project_key", "sk-proj-"),
        ("github_pat", "ghp_"),
        ("github_oauth", "gho_"),
        ("slack_token", "xoxb-"),
    ];
    for (rule, marker) in fixed_markers {
        if content.contains(marker) {
            return GuardCheckResult {
                guard: GuardKind::SecretScan,
                verdict: GuardVerdict::Block {
                    reason: format!("blocked potential secret ({rule}) in {file_label}"),
                },
                detail: format!("matched {rule}"),
            };
        }
    }

    if contains_aws_access_key(content) {
        return GuardCheckResult {
            guard: GuardKind::SecretScan,
            verdict: GuardVerdict::Block {
                reason: format!("blocked AWS access key pattern in {file_label}"),
            },
            detail: "matched aws_access_key_id".to_string(),
        };
    }

    for line in content.lines() {
        let lower = line.trim().to_ascii_lowercase();
        if (lower.starts_with("api_key")
            || lower.starts_with("secret_key")
            || lower.contains("password="))
            && let Some((_, rhs)) = line.split_once('=')
        {
            let trimmed_val = rhs.trim().trim_matches('"').trim_matches('\'');
            if trimmed_val.len() >= 12
                && !trimmed_val.contains("REDACTED")
                && !trimmed_val.contains("example")
                && !trimmed_val.starts_with('$')
            {
                return GuardCheckResult {
                    guard: GuardKind::SecretScan,
                    verdict: GuardVerdict::Block {
                        reason: format!("blocked inline credential assignment in {file_label}"),
                    },
                    detail: "inline assignment".to_string(),
                };
            }
        }
    }

    GuardCheckResult {
        guard: GuardKind::SecretScan,
        verdict: GuardVerdict::Allow,
        detail: format!("clean: {file_label}"),
    }
}

fn contains_aws_access_key(content: &str) -> bool {
    let bytes = content.as_bytes();
    if bytes.len() < 20 {
        return false;
    }
    for window in bytes.windows(20) {
        if window.starts_with(b"AKIA")
            && window[4..]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

/// Validates target write paths stay inside the workspace root and avoid protected VCS/credential dirs.
pub fn run_protect_paths(repo_root: &Path, target_path: &Path) -> GuardCheckResult {
    let normalized = target_path.to_string_lossy().replace('\\', "/");
    let forbidden_segments = [
        ".git/hooks",
        ".git/config",
        ".git/HEAD",
        "/.ssh/",
        "/.aws/",
        "/etc/",
    ];
    for seg in forbidden_segments {
        if normalized.contains(seg) || normalized == seg.trim_start_matches('/') {
            return GuardCheckResult {
                guard: GuardKind::ProtectPaths,
                verdict: GuardVerdict::Block {
                    reason: format!("write target '{}' hits protected path '{seg}'", normalized),
                },
                detail: normalized,
            };
        }
    }

    let candidate = if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        repo_root.join(target_path)
    };
    let canonical_root = canonicalize_deepest(repo_root);
    let resolved = canonicalize_deepest(&candidate);

    if !resolved.starts_with(&canonical_root) {
        return GuardCheckResult {
            guard: GuardKind::ProtectPaths,
            verdict: GuardVerdict::Block {
                reason: format!(
                    "target '{}' escapes workspace root '{}'",
                    target_path.display(),
                    repo_root.display()
                ),
            },
            detail: normalized,
        };
    }

    GuardCheckResult {
        guard: GuardKind::ProtectPaths,
        verdict: GuardVerdict::Allow,
        detail: normalized,
    }
}

fn canonicalize_deepest(path: &Path) -> PathBuf {
    let normalized = lexical_normalize(path);
    let mut suffix = Vec::new();
    let mut current = normalized.as_path();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(current) {
            let mut result = canonical;
            for component in suffix.into_iter().rev() {
                result.push(component);
            }
            return result;
        }
        match (current.file_name(), current.parent()) {
            (Some(name), Some(parent)) => {
                suffix.push(name.to_os_string());
                current = parent;
            }
            _ => return normalized,
        }
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut stack = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                if !stack.is_empty() {
                    stack.pop();
                }
            }
            std::path::Component::CurDir => {}
            other => stack.push(other),
        }
    }
    stack.iter().collect()
}

/// Runs deterministic local `ProtectPaths` + `SecretScan` checks over candidate paths without
/// writing files. A guard the policy turns off is not run; it is reported once as disabled.
pub fn run_local_guard_sweep(
    repo_root: &Path,
    candidate_paths: &[PathBuf],
    policy: &GuardPolicy,
) -> Vec<GuardCheckResult> {
    let protect_paths = policy.mode_for_kind(GuardKind::ProtectPaths) != GuardMode::Off;
    let secret_scan = policy.mode_for_kind(GuardKind::SecretScan) != GuardMode::Off;
    let mut results = Vec::new();
    for path in candidate_paths {
        if protect_paths {
            // Short-circuit on the verdict after the policy: a protect-paths guard set to warn
            // does not stop the write, so the secret scan must still look at the file.
            let applied = policy.apply(run_protect_paths(repo_root, path));
            let blocked = applied.is_blocked();
            results.push(applied);
            if blocked {
                continue;
            }
        }
        if !secret_scan {
            continue;
        }
        let abs = if path.is_absolute() {
            path.clone()
        } else {
            repo_root.join(path)
        };
        if abs.is_file()
            && let Ok(content) = std::fs::read_to_string(&abs)
        {
            results.push(policy.apply(run_secret_scan(&content, &path.to_string_lossy())));
        }
    }
    if results.is_empty() && (protect_paths || secret_scan) {
        results.push(GuardCheckResult {
            guard: GuardKind::ProtectPaths,
            verdict: GuardVerdict::Allow,
            detail: "no candidate files supplied".to_string(),
        });
    }
    for (enabled, guard) in [
        (protect_paths, GuardKind::ProtectPaths),
        (secret_scan, GuardKind::SecretScan),
    ] {
        if !enabled {
            results.push(disabled_result(guard));
        }
    }
    results
}

pub async fn run_preflight_guard(client: &ForgeClient, repo_root: &Path) -> GuardCheckResult {
    if !repo_root.join(".forge").is_dir() {
        return GuardCheckResult {
            guard: GuardKind::Preflight,
            verdict: GuardVerdict::Warn {
                reason: "ForgeKit is not initialized in this workspace (.forge/ absent)"
                    .to_string(),
            },
            detail: "skipping repo write until user consent".to_string(),
        };
    }
    match client.preflight(repo_root, None).await {
        Ok(val) => GuardCheckResult {
            guard: GuardKind::Preflight,
            verdict: GuardVerdict::Allow,
            detail: summarize_json_guard(&val, "preflight ok"),
        },
        Err(err) => GuardCheckResult {
            guard: GuardKind::Preflight,
            verdict: GuardVerdict::Block {
                reason: err.to_string(),
            },
            detail: "preflight failed".to_string(),
        },
    }
}

pub async fn run_substrate_guard(client: &ForgeClient, repo_root: &Path) -> GuardCheckResult {
    if !repo_root.join(".forge").is_dir() {
        return GuardCheckResult {
            guard: GuardKind::Substrate,
            verdict: GuardVerdict::Warn {
                reason: "ForgeKit substrate requires .forge/ onboarding first".to_string(),
            },
            detail: "uninitialized workspace".to_string(),
        };
    }
    match client.substrate(repo_root, None).await {
        Ok(val) => GuardCheckResult {
            guard: GuardKind::Substrate,
            verdict: GuardVerdict::Allow,
            detail: summarize_json_guard(&val, "substrate ok"),
        },
        Err(err) => GuardCheckResult {
            guard: GuardKind::Substrate,
            verdict: GuardVerdict::Block {
                reason: err.to_string(),
            },
            detail: "substrate failed".to_string(),
        },
    }
}

pub async fn run_impact_guard(
    client: &ForgeClient,
    repo_root: &Path,
    target: &str,
) -> GuardCheckResult {
    if !repo_root.join(".forge").is_dir() {
        return GuardCheckResult {
            guard: GuardKind::Impact,
            verdict: GuardVerdict::Warn {
                reason: "ForgeKit impact check skipped until .forge/ is initialized".to_string(),
            },
            detail: target.to_string(),
        };
    }
    match client.impact(repo_root, target).await {
        Ok(val) => GuardCheckResult {
            guard: GuardKind::Impact,
            verdict: GuardVerdict::Allow,
            detail: summarize_json_guard(&val, "impact computed"),
        },
        Err(err) => GuardCheckResult {
            guard: GuardKind::Impact,
            verdict: GuardVerdict::Warn {
                reason: err.to_string(),
            },
            detail: target.to_string(),
        },
    }
}

pub async fn run_precommit_gate(
    client: &ForgeClient,
    repo_root: &Path,
    staged_files: &[PathBuf],
    policy: &GuardPolicy,
) -> GuardCheckResult {
    let sweep = run_local_guard_sweep(repo_root, staged_files, policy);
    if let Some(blocked) = sweep.iter().find(|entry| entry.is_blocked()) {
        return GuardCheckResult {
            guard: GuardKind::PrecommitGate,
            verdict: blocked.verdict.clone(),
            detail: blocked.detail.clone(),
        };
    }
    if !repo_root.join(".forge").is_dir() {
        return GuardCheckResult {
            guard: GuardKind::PrecommitGate,
            verdict: GuardVerdict::Allow,
            detail: "local secret & protect-path sweep clean (.forge/ uninitialized)".to_string(),
        };
    }
    match client.run(repo_root, "precommit", &[]).await {
        Ok(val) => GuardCheckResult {
            guard: GuardKind::PrecommitGate,
            verdict: GuardVerdict::Allow,
            detail: summarize_json_guard(&val, "precommit gate passed"),
        },
        Err(err) => GuardCheckResult {
            guard: GuardKind::PrecommitGate,
            verdict: GuardVerdict::Block {
                reason: err.to_string(),
            },
            detail: "forge precommit failed".to_string(),
        },
    }
}

pub async fn run_verify_on_done(client: &ForgeClient, repo_root: &Path) -> GuardCheckResult {
    if !repo_root.join(".forge").is_dir() {
        return GuardCheckResult {
            guard: GuardKind::VerifyOnDone,
            verdict: GuardVerdict::Warn {
                reason: "verify-on-done skipped (.forge/ absent — never faking PASS)".to_string(),
            },
            detail: "not configured".to_string(),
        };
    }
    match client.verify(repo_root, None).await {
        Ok(val) => {
            let verdict_str = val
                .get("verdict")
                .or_else(|| val.get("status"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            if verdict_str.eq_ignore_ascii_case("fail") {
                GuardCheckResult {
                    guard: GuardKind::VerifyOnDone,
                    verdict: GuardVerdict::Block {
                        reason: format!("forge verify verdict: {verdict_str}"),
                    },
                    detail: summarize_json_guard(&val, "verify failed"),
                }
            } else {
                GuardCheckResult {
                    guard: GuardKind::VerifyOnDone,
                    verdict: GuardVerdict::Allow,
                    detail: format!("verdict={verdict_str}"),
                }
            }
        }
        Err(err) => GuardCheckResult {
            guard: GuardKind::VerifyOnDone,
            verdict: GuardVerdict::Block {
                reason: err.to_string(),
            },
            detail: "forge verify errored".to_string(),
        },
    }
}

fn summarize_json_guard(value: &serde_json::Value, fallback: &str) -> String {
    value
        .get("summary")
        .or_else(|| value.get("verdict"))
        .or_else(|| value.get("status"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| fallback.to_string())
}
