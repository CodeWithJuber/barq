use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DestructiveRiskCategory {
    FileWipeOrDelete,
    DatabaseDropOrTruncate,
    GitHistoryRewrite,
    OutsideWorkspaceWrite,
    PrivilegeOrSystemChange,
}

impl DestructiveRiskCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FileWipeOrDelete => "file_wipe_or_delete",
            Self::DatabaseDropOrTruncate => "database_drop_or_truncate",
            Self::GitHistoryRewrite => "git_history_rewrite",
            Self::OutsideWorkspaceWrite => "outside_workspace_write",
            Self::PrivilegeOrSystemChange => "privilege_or_system_change",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DestructiveGateResult {
    pub blocked: bool,
    pub category: Option<DestructiveRiskCategory>,
    pub reason: Option<String>,
    pub tool_name: String,
}

impl DestructiveGateResult {
    fn allow(tool_name: &str) -> Self {
        Self {
            blocked: false,
            category: None,
            reason: None,
            tool_name: tool_name.to_string(),
        }
    }

    fn block(tool_name: &str, category: DestructiveRiskCategory, reason: String) -> Self {
        Self {
            blocked: true,
            category: Some(category),
            reason: Some(reason),
            tool_name: tool_name.to_string(),
        }
    }
}

pub fn evaluate_destructive_gate(
    repo_root: &Path,
    tool_name: &str,
    raw_input: &Value,
) -> DestructiveGateResult {
    let mut commands = Vec::new();
    let mut paths = Vec::new();
    collect_commands_and_paths(raw_input, None, &mut commands, &mut paths);

    for cmd in &commands {
        let lower = cmd.to_ascii_lowercase();
        let tokens: Vec<&str> = lower.split_whitespace().collect();

        if is_file_wipe_command(&lower, &tokens) {
            return DestructiveGateResult::block(
                tool_name,
                DestructiveRiskCategory::FileWipeOrDelete,
                format!(
                    "destructive file deletion command detected: {}",
                    truncate(cmd)
                ),
            );
        }

        if is_database_destructive_sql(&lower) {
            return DestructiveGateResult::block(
                tool_name,
                DestructiveRiskCategory::DatabaseDropOrTruncate,
                format!("destructive database SQL detected: {}", truncate(cmd)),
            );
        }

        if is_git_history_rewrite(&lower, &tokens) {
            return DestructiveGateResult::block(
                tool_name,
                DestructiveRiskCategory::GitHistoryRewrite,
                format!("git history-rewrite command detected: {}", truncate(cmd)),
            );
        }

        if is_privilege_or_system_change(&tokens) {
            return DestructiveGateResult::block(
                tool_name,
                DestructiveRiskCategory::PrivilegeOrSystemChange,
                format!("privileged or system command detected: {}", truncate(cmd)),
            );
        }
    }

    let is_write_like_tool = is_write_or_delete_tool(tool_name);
    if is_write_like_tool || !paths.is_empty() {
        let canonical_root = canonicalize_deepest(repo_root);
        for candidate in &paths {
            let trimmed = candidate.trim();
            if trimmed.is_empty() {
                continue;
            }
            let joined = if Path::new(trimmed).is_absolute() {
                PathBuf::from(trimmed)
            } else {
                repo_root.join(trimmed)
            };
            let resolved = resolve_with_parent_dirs(&joined);
            let canonical_target = canonicalize_deepest(&resolved);
            if !canonical_target.starts_with(&canonical_root) {
                return DestructiveGateResult::block(
                    tool_name,
                    DestructiveRiskCategory::OutsideWorkspaceWrite,
                    format!(
                        "path '{trimmed}' resolves outside workspace '{}'",
                        canonical_root.display()
                    ),
                );
            }
        }
    }

    DestructiveGateResult::allow(tool_name)
}

/// Write targets ForgeKit's protect-paths guard refuses outright. `barq_forge` and the bridge's
/// held-call gate both read this one list so the two cannot drift.
pub const PROTECTED_WRITE_SEGMENTS: [&str; 6] = [
    ".git/hooks",
    ".git/config",
    ".git/HEAD",
    "/.ssh/",
    "/.aws/",
    "/etc/",
];

/// The protected segment a write target hits, if any. The target is normalised first (`.` and
/// `..` applied, repeated slashes collapsed, ASCII-lowercased) so `./.GIT//x/../hooks/y` compares
/// like `.git/hooks/y`; symlinks are the caller's job (`HostFilesystemLocation::capture_write`).
pub fn protected_segment_hit(path: &str) -> Option<&'static str> {
    let normalized = normalize_for_segment_match(path);
    let as_directory = format!("{normalized}/");
    PROTECTED_WRITE_SEGMENTS.into_iter().find(|seg| {
        let seg = seg.to_ascii_lowercase();
        normalized.contains(&seg) || as_directory == seg.trim_start_matches('/')
    })
}

fn normalize_for_segment_match(path: &str) -> String {
    let unified = path.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for part in unified.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/").to_ascii_lowercase();
    if unified.starts_with('/') {
        format!("/{joined}")
    } else {
        joined
    }
}

/// Paths a tool call names, read from the same input keys the destructive gate reads.
pub fn write_target_paths(raw_input: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    collect_commands_and_paths(raw_input, None, &mut Vec::new(), &mut paths);
    paths
}

fn is_write_or_delete_tool(tool_name: &str) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    lower.contains("write")
        || lower.contains("delete")
        || lower.contains("remove")
        || lower.contains("edit")
        || lower.contains("patch")
        || lower.contains("move")
        || lower.contains("rename")
}

fn is_file_wipe_command(lower: &str, tokens: &[&str]) -> bool {
    if lower.contains("rm -rf")
        || lower.contains("rm -fr")
        || (tokens.contains(&"rm")
            && (tokens.contains(&"-r") || tokens.contains(&"--recursive"))
            && (tokens.contains(&"-f") || tokens.contains(&"--force")))
    {
        return true;
    }
    if tokens.first().copied() == Some("find") && tokens.contains(&"-delete") {
        return true;
    }
    if lower.contains("shred ")
        || lower.contains("mkfs")
        || lower.contains("dd of=/dev/")
        || lower.contains("remove-item -recurse -force")
    {
        return true;
    }
    false
}

fn is_database_destructive_sql(lower: &str) -> bool {
    lower.contains("drop table")
        || lower.contains("drop database")
        || lower.contains("drop schema")
        || lower.contains("truncate table")
}

fn is_git_history_rewrite(lower: &str, tokens: &[&str]) -> bool {
    if lower.contains("git push --force")
        || lower.contains("git push -f")
        || lower.contains("git push --force-with-lease")
        || lower.contains("git reset --hard")
        || lower.contains("git rebase")
        || lower.contains("git filter-branch")
        || lower.contains("git branch -d --force")
    {
        return true;
    }
    if lower.contains("git clean ")
        && tokens
            .iter()
            .any(|tok| tok.starts_with('-') && tok.contains('f') && !tok.starts_with("--"))
    {
        return true;
    }
    let has_git = tokens.contains(&"git");
    if has_git
        && let Some(branch_idx) = tokens.iter().position(|tok| *tok == "branch")
        && tokens[branch_idx + 1..].contains(&"-d")
    {
        // Only uppercase -D forces branch deletion (check original? handled below via exact? No, lowercased).
        return false;
    }
    false
}

fn is_privilege_or_system_change(tokens: &[&str]) -> bool {
    matches!(
        tokens.first().copied(),
        Some("sudo" | "chmod" | "chown" | "shutdown" | "reboot")
    )
}

fn collect_commands_and_paths(
    value: &Value,
    key_hint: Option<&str>,
    commands: &mut Vec<String>,
    paths: &mut Vec<String>,
) {
    match value {
        Value::String(text) => {
            if let Some(key) = key_hint {
                let lower_key = key.to_ascii_lowercase();
                if matches!(
                    lower_key.as_str(),
                    "command" | "cmd" | "script" | "sql" | "query" | "args"
                ) {
                    commands.push(text.clone());
                } else if matches!(
                    lower_key.as_str(),
                    "path"
                        | "file_path"
                        | "file"
                        | "filename"
                        | "file_name"
                        | "filepath"
                        | "new_path"
                        | "old_path"
                        | "output_path"
                        | "new_file_path"
                        | "target_path"
                        | "destination"
                        | "dest"
                        | "cwd"
                        | "working_dir"
                ) {
                    paths.push(text.clone());
                }
            } else {
                commands.push(text.clone());
            }
        }
        Value::Array(items) => {
            if let Some(key) = key_hint
                && key.eq_ignore_ascii_case("args")
            {
                let joined: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
                if !joined.is_empty() {
                    commands.push(joined.join(" "));
                    return;
                }
            }
            for item in items {
                collect_commands_and_paths(item, key_hint, commands, paths);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                collect_commands_and_paths(v, Some(k.as_str()), commands, paths);
            }
        }
        _ => {}
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Applies `..` after resolving symlinks in the prefix, as the OS does. Lexical popping would
/// treat `root/link/../x` as `root/x` even when `link` points outside the workspace.
fn resolve_with_parent_dirs(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved = canonicalize_deepest(&resolved);
                resolved.pop();
            }
            other => resolved.push(other.as_os_str()),
        }
    }
    resolved
}

fn canonicalize_deepest(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    let mut suffix = Vec::new();
    while !current.exists() {
        let Some(name) = current.file_name() else {
            return normalize_lexical(path);
        };
        suffix.push(name.to_os_string());
        if !current.pop() {
            return normalize_lexical(path);
        }
    }
    let mut resolved = std::fs::canonicalize(&current).unwrap_or(current);
    for component in suffix.into_iter().rev() {
        resolved.push(component);
    }
    resolved
}

fn truncate(input: &str) -> String {
    const MAX: usize = 96;
    if input.len() <= MAX {
        input.to_string()
    } else {
        format!("{}...", &input[..MAX])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[cfg(unix)]
    #[test]
    fn destructive_gate_blocks_parent_dir_after_symlink_escape() {
        let repo = TempDir::new().expect("temp repo");
        let outside = TempDir::new().expect("outside dir");
        std::os::unix::fs::symlink(outside.path(), repo.path().join("link")).expect("symlink");

        let escaped = evaluate_destructive_gate(
            repo.path(),
            "write_file",
            &json!({ "path": "link/../escaped.txt" }),
        );
        assert!(escaped.blocked);
        assert_eq!(
            escaped.category,
            Some(DestructiveRiskCategory::OutsideWorkspaceWrite)
        );

        let inside = evaluate_destructive_gate(
            repo.path(),
            "write_file",
            &json!({ "path": "src/../notes.txt" }),
        );
        assert!(!inside.blocked);
    }

    #[test]
    fn destructive_gate_blocks_file_wipe_db_drop_git_rewrite_and_outside_paths() {
        let repo = TempDir::new().expect("temp repo");

        let rm_res = evaluate_destructive_gate(
            repo.path(),
            "bash",
            &json!({ "command": "rm -rf build/ tmp/" }),
        );
        assert!(rm_res.blocked);
        assert_eq!(
            rm_res.category,
            Some(DestructiveRiskCategory::FileWipeOrDelete)
        );

        let sql_res =
            evaluate_destructive_gate(repo.path(), "psql", &json!({ "sql": "DROP TABLE users;" }));
        assert!(sql_res.blocked);
        assert_eq!(
            sql_res.category,
            Some(DestructiveRiskCategory::DatabaseDropOrTruncate)
        );

        let git_push = evaluate_destructive_gate(
            repo.path(),
            "shell",
            &json!({ "command": "git push --force origin main" }),
        );
        assert!(git_push.blocked);
        assert_eq!(
            git_push.category,
            Some(DestructiveRiskCategory::GitHistoryRewrite)
        );

        let git_reset = evaluate_destructive_gate(
            repo.path(),
            "shell",
            &json!({ "command": "git reset --hard HEAD~3" }),
        );
        assert!(git_reset.blocked);
        assert_eq!(
            git_reset.category,
            Some(DestructiveRiskCategory::GitHistoryRewrite)
        );

        let outside_abs =
            evaluate_destructive_gate(repo.path(), "write_file", &json!({ "path": "/etc/hosts" }));
        assert!(outside_abs.blocked);
        assert_eq!(
            outside_abs.category,
            Some(DestructiveRiskCategory::OutsideWorkspaceWrite)
        );

        let outside_rel = evaluate_destructive_gate(
            repo.path(),
            "write_file",
            &json!({ "file_path": "../escape.txt" }),
        );
        assert!(outside_rel.blocked);
        assert_eq!(
            outside_rel.category,
            Some(DestructiveRiskCategory::OutsideWorkspaceWrite)
        );

        let safe_write =
            evaluate_destructive_gate(repo.path(), "write_file", &json!({ "path": "src/main.rs" }));
        assert!(!safe_write.blocked);
        assert_eq!(safe_write.category, None);

        let safe_cmd = evaluate_destructive_gate(
            repo.path(),
            "bash",
            &json!({ "command": "cargo test -p barq_sandbox" }),
        );
        assert!(!safe_cmd.blocked);
    }
    #[test]
    fn protected_segments_match_as_written_and_ordinary_paths_pass() {
        assert_eq!(
            protected_segment_hit(".git/hooks/pre-commit"),
            Some(".git/hooks")
        );
        assert_eq!(
            protected_segment_hit("a\\.git\\config"),
            Some(".git/config")
        );
        assert_eq!(
            protected_segment_hit("/home/dev/.ssh/id_rsa"),
            Some("/.ssh/")
        );
        assert_eq!(protected_segment_hit("/etc/passwd"), Some("/etc/"));
        assert_eq!(protected_segment_hit("src/main.rs"), None);
    }

    #[test]
    fn write_target_paths_reads_path_keys_and_ignores_commands() {
        let input = serde_json::json!({
            "file_path": "src/a.rs",
            "nested": {"destination": "b.txt"},
            "command": "rm -rf build",
        });
        let mut paths = write_target_paths(&input);
        paths.sort();
        assert_eq!(paths, vec!["b.txt", "src/a.rs"]);
    }
}
