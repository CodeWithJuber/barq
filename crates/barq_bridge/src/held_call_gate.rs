//! Guard modes applied to tool calls Mizan holds for approval.
//!
//! The bridge never sees a server-side tool call it is not asked about, so this is a gate only for
//! held calls. Calls Mizan runs without holding them (`auto` mode) are out of its reach. The tools
//! Barq runs itself (`client_tools`) pass through it on every call.

use barq_sandbox::{
    HostFilesystemLocation, SandboxError, protected_segment_hit, write_target_paths,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// Guard id shared with `barq_forge::GuardRegistry` and the `barq.forgekit_guards` setting.
pub const PROTECT_PATHS_GUARD: &str = "protect-paths";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldCallGate {
    Allow,
    /// Ask the developer as usual, but say which guard objected.
    Warn(String),
    /// Refuse the call without asking.
    Block(String),
}

/// Judges every write target the call names. Shell commands are not parsed for targets, the same
/// as ForgeKit's own hook, which reads `file_path`/`path` only; a held command still goes to the
/// developer, with the destructive gate's escalation.
pub fn protect_paths_gate(
    repo_root: &Path,
    raw_input: &Value,
    guard_modes: &BTreeMap<String, String>,
) -> HeldCallGate {
    let mode = guard_modes.get(PROTECT_PATHS_GUARD).map(String::as_str);
    if mode == Some("off") {
        return HeldCallGate::Allow;
    }
    let Some(reason) = write_targets(repo_root, raw_input) else {
        return HeldCallGate::Allow;
    };
    // An unrecognised mode stays `block`: a hard guard fails closed.
    match mode {
        Some("warn") => HeldCallGate::Warn(reason),
        _ => HeldCallGate::Block(reason),
    }
}

/// The first reason any named write target is protected. Each target is checked on its own, so a
/// destructive command in the same input cannot hide an escaping path.
fn write_targets(repo_root: &Path, raw_input: &Value) -> Option<String> {
    write_target_paths(raw_input)
        .iter()
        .find_map(|path| protected_reason(repo_root, path))
}

fn protected_reason(repo_root: &Path, path: &str) -> Option<String> {
    if let Some(segment) = protected_segment_hit(path) {
        return Some(format!(
            "write target '{path}' hits protected path '{segment}'"
        ));
    }
    // Resolves symlinks and `..`, then refuses anything outside the workspace or inside `.git`
    // or the sandbox control plane. Any other failure (unresolvable `..` tail, missing workspace)
    // also blocks: not being able to place the target is not evidence that it is safe.
    match HostFilesystemLocation::capture_write(repo_root, Path::new(path)) {
        Ok(_) => None,
        Err(SandboxError::PathEscape { workspace, .. }) => Some(format!(
            "write target '{path}' resolves outside workspace '{workspace}'"
        )),
        Err(SandboxError::ReadOnlyProtectedPath(resolved)) => Some(format!(
            "write target '{path}' resolves into protected path '{resolved}'"
        )),
        Err(other) => Some(format!(
            "write target '{path}' could not be resolved safely ({other})"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn gate_in(repo: &Path, input: Value, modes: &[(&str, &str)]) -> HeldCallGate {
        let modes = modes
            .iter()
            .map(|(id, mode)| (id.to_string(), mode.to_string()))
            .collect();
        protect_paths_gate(repo, &input, &modes)
    }

    fn gate(input: Value, modes: &[(&str, &str)]) -> HeldCallGate {
        let repo = TempDir::new().expect("temp repo");
        gate_in(repo.path(), input, modes)
    }

    #[test]
    fn a_write_into_git_hooks_is_blocked_by_default() {
        let verdict = gate(json!({"path": ".git/hooks/pre-commit"}), &[]);
        assert!(matches!(verdict, HeldCallGate::Block(reason) if reason.contains(".git/hooks")));
    }

    #[test]
    fn a_write_outside_the_workspace_is_blocked_by_default() {
        let verdict = gate(json!({"path": "../../escape.txt"}), &[]);
        assert!(matches!(verdict, HeldCallGate::Block(reason) if reason.contains("outside")));
    }

    #[test]
    fn warn_mode_keeps_the_reason_but_does_not_refuse() {
        let verdict = gate(
            json!({"path": ".git/hooks/pre-commit"}),
            &[("protect-paths", "warn")],
        );
        assert!(matches!(verdict, HeldCallGate::Warn(_)));
    }

    #[test]
    fn off_mode_skips_the_guard() {
        let verdict = gate(
            json!({"path": ".git/hooks/pre-commit"}),
            &[("protect-paths", "off")],
        );
        assert_eq!(verdict, HeldCallGate::Allow);
    }

    #[test]
    fn an_unknown_mode_string_fails_closed() {
        let verdict = gate(
            json!({"path": ".git/hooks/pre-commit"}),
            &[("protect-paths", "wanr")],
        );
        assert!(matches!(verdict, HeldCallGate::Block(_)));
    }

    #[test]
    fn an_ordinary_workspace_write_passes() {
        assert_eq!(
            gate(json!({"path": "src/main.rs"}), &[]),
            HeldCallGate::Allow
        );
    }

    #[test]
    fn other_guards_modes_do_not_change_protect_paths() {
        let verdict = gate(
            json!({"path": ".git/hooks/pre-commit"}),
            &[("doom-loop", "off")],
        );
        assert!(matches!(verdict, HeldCallGate::Block(_)));
    }
    #[test]
    fn a_destructive_command_in_the_same_input_cannot_hide_an_escaping_path() {
        let verdict = gate(
            json!({"command": "rm -rf build", "path": "../../escape.txt"}),
            &[],
        );
        assert!(matches!(verdict, HeldCallGate::Block(reason) if reason.contains("outside")));
    }

    #[test]
    fn dot_segments_repeated_slashes_and_case_do_not_dodge_the_segment_list() {
        for path in [
            "./.git/./hooks/pre-commit",
            ".git//hooks/pre-commit",
            ".GIT/Hooks/pre-commit",
            "src/../.git/hooks/pre-commit",
            ".git\\hooks\\pre-commit",
        ] {
            assert!(
                matches!(gate(json!({"path": path}), &[]), HeldCallGate::Block(_)),
                "{path} must be blocked"
            );
        }
    }

    #[test]
    fn other_path_keys_are_read() {
        for key in ["file", "filename", "filepath", "new_path", "output_path"] {
            let verdict = gate(json!({ key: ".git/hooks/pre-commit" }), &[]);
            assert!(
                matches!(verdict, HeldCallGate::Block(_)),
                "{key} must be read"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_into_dot_git_is_blocked_after_resolution() {
        let repo = TempDir::new().expect("temp repo");
        std::fs::create_dir_all(repo.path().join(".git/hooks")).expect("git dir");
        std::os::unix::fs::symlink(repo.path().join(".git"), repo.path().join("innocent"))
            .expect("symlink");
        let verdict = gate_in(
            repo.path(),
            json!({"path": "innocent/hooks/pre-commit"}),
            &[],
        );
        assert!(
            matches!(verdict, HeldCallGate::Block(reason) if reason.contains("protected path"))
        );
    }
    #[test]
    fn a_target_that_cannot_be_resolved_fails_closed() {
        // capture_write answers Io for a path whose missing tail ends in `..`, so an error is not
        // evidence the path is safe.
        for path in ["nonexistent/../../escape.txt", "gone/../.."] {
            let verdict = gate(json!({ "path": path }), &[]);
            assert!(
                matches!(verdict, HeldCallGate::Block(_)),
                "{path} must be blocked, got {verdict:?}"
            );
        }
    }

    #[test]
    fn an_unresolvable_workspace_blocks_instead_of_allowing() {
        let verdict = gate_in(
            Path::new("/barq-test-no-such-workspace"),
            json!({"path": "src/main.rs"}),
            &[],
        );
        assert!(matches!(verdict, HeldCallGate::Block(_)), "{verdict:?}");
    }

    #[test]
    fn a_new_file_in_a_directory_that_does_not_exist_yet_is_still_allowed() {
        let verdict = gate(json!({"path": "src/brand_new_dir/mod.rs"}), &[]);
        assert_eq!(verdict, HeldCallGate::Allow);
    }
}
