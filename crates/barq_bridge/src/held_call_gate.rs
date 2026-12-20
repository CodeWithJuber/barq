//! Guard modes applied to tool calls Mizan holds for approval.
//!
//! The bridge never sees a tool call it is not asked about, so this is a gate only for held
//! calls. Calls Mizan runs without holding them (`auto` mode) are out of its reach.

use barq_sandbox::{
    DestructiveGateResult, DestructiveRiskCategory, protected_segment_hit, write_target_paths,
};
use serde_json::Value;
use std::collections::BTreeMap;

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

/// `destructive` is the result the caller already computed for the same call, so the
/// workspace-escape check runs once.
pub fn protect_paths_gate(
    destructive: &DestructiveGateResult,
    raw_input: &Value,
    guard_modes: &BTreeMap<String, String>,
) -> HeldCallGate {
    let mode = guard_modes.get(PROTECT_PATHS_GUARD).map(String::as_str);
    if mode == Some("off") {
        return HeldCallGate::Allow;
    }
    let Some(reason) = protected_write_reason(destructive, raw_input) else {
        return HeldCallGate::Allow;
    };
    // An unrecognised mode stays `block`: a hard guard fails closed.
    match mode {
        Some("warn") => HeldCallGate::Warn(reason),
        _ => HeldCallGate::Block(reason),
    }
}

fn protected_write_reason(
    destructive: &DestructiveGateResult,
    raw_input: &Value,
) -> Option<String> {
    for path in write_target_paths(raw_input) {
        if let Some(segment) = protected_segment_hit(&path) {
            return Some(format!(
                "write target '{path}' hits protected path '{segment}'"
            ));
        }
    }
    if destructive.category == Some(DestructiveRiskCategory::OutsideWorkspaceWrite) {
        return destructive.reason.clone();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use barq_sandbox::evaluate_destructive_gate;
    use serde_json::json;
    use tempfile::TempDir;

    fn gate(input: Value, modes: &[(&str, &str)]) -> HeldCallGate {
        let repo = TempDir::new().expect("temp repo");
        let destructive = evaluate_destructive_gate(repo.path(), "write_file", &input);
        let modes = modes
            .iter()
            .map(|(id, mode)| (id.to_string(), mode.to_string()))
            .collect();
        protect_paths_gate(&destructive, &input, &modes)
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
}
