//! Per-guard modes over the guards ForgeKit ships in `hooks/hooks.json`.
//!
//! The guard list is read from the bundle, so a guard added in a later ForgeKit release shows up
//! in settings with no Barq change. A mode only ever changes how a verdict is *reported*; the
//! guard itself is unchanged.

use crate::error::ForgeError;
use crate::guards::{GuardCheckResult, GuardKind, GuardVerdict};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

/// Ordered by strictness, so `Off < Warn < Block` and "tighten" means "greater or equal".
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum GuardMode {
    Off,
    Warn,
    #[default]
    Block,
}

impl GuardMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Warn => "warn",
            Self::Block => "block",
        }
    }
}

/// Guards whose removal changes what an agent can destroy or ship. Turning one down is allowed
/// only from user settings and is always reported (`GuardPolicy::loosened_hard_guards`).
pub const HARD_GUARDS: &[&str] = &[
    "protect-paths",
    "dep-gate",
    "completion-gate",
    "cortex:plan-gate",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardSpec {
    pub id: String,
    pub event: String,
    pub matcher: Option<String>,
    pub hard: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuardRegistry {
    pub guards: Vec<GuardSpec>,
}

impl GuardRegistry {
    /// One entry per distinct guard id. `cortex.sh capture` is wired twice in the bundle (edits,
    /// then reads); both wirings are one guard to the user.
    pub fn from_hooks_json(raw: &str) -> Result<Self, ForgeError> {
        let root: serde_json::Value = serde_json::from_str(raw)
            .map_err(|error| ForgeError::Registry(format!("hooks.json is not JSON: {error}")))?;
        let events = root
            .get("hooks")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| ForgeError::Registry("hooks.json has no `hooks` object".to_string()))?;
        let mut guards: Vec<GuardSpec> = Vec::new();
        for (event, groups) in events {
            for group in groups.as_array().into_iter().flatten() {
                let matcher = group
                    .get("matcher")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                for hook in group
                    .get("hooks")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let Some(id) = hook_guard_id(hook) else {
                        continue;
                    };
                    if guards.iter().any(|guard| guard.id == id) {
                        continue;
                    }
                    guards.push(GuardSpec {
                        hard: HARD_GUARDS.contains(&id.as_str()),
                        id,
                        event: event.clone(),
                        matcher: matcher.clone(),
                    });
                }
            }
        }
        if guards.is_empty() {
            return Err(ForgeError::Registry(
                "hooks.json lists no guard commands".to_string(),
            ));
        }
        Ok(Self { guards })
    }

    pub fn load(bundle_dir: &Path) -> Result<Self, ForgeError> {
        let path = bundle_dir.join("hooks").join("hooks.json");
        let raw = std::fs::read_to_string(&path).map_err(|error| {
            ForgeError::Registry(format!("cannot read {}: {error}", path.display()))
        })?;
        Self::from_hooks_json(&raw)
    }

    /// The registry of the bundled ForgeKit, read once.
    pub fn bundled() -> Option<&'static Self> {
        static BUNDLED: OnceLock<Option<GuardRegistry>> = OnceLock::new();
        BUNDLED
            .get_or_init(|| {
                let dir = crate::client::resolve_bundled_forgekit_dir(None)?;
                Self::load(&dir)
                    .map_err(|error| log::warn!("ForgeKit guard registry unavailable: {error}"))
                    .ok()
            })
            .as_ref()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.guards.iter().any(|guard| guard.id == id)
    }
}

/// `<script stem>` or `<script stem>:<first argument>`, from the launcher's argv:
/// `run.mjs --event <Event> <script> [arg]`.
fn hook_guard_id(hook: &serde_json::Value) -> Option<String> {
    let args: Vec<&str> = hook
        .get("args")?
        .as_array()?
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    let event_flag = args.iter().position(|arg| *arg == "--event")?;
    let script = Path::new(args.get(event_flag + 2)?);
    let stem = script.file_stem()?.to_str()?;
    Some(match args.get(event_flag + 3) {
        Some(arg) => format!("{stem}:{arg}"),
        None => stem.to_string(),
    })
}

/// The guard whose mode governs a native check, if a hook-backed one exists.
pub fn guard_id_for_kind(kind: GuardKind) -> Option<&'static str> {
    match kind {
        GuardKind::Preflight => Some("cortex:preflight"),
        GuardKind::Substrate | GuardKind::Impact => Some("cortex:pre-edit"),
        GuardKind::SecretScan => Some("secret-redact"),
        GuardKind::ProtectPaths => Some("protect-paths"),
        GuardKind::DoomLoop => Some("doom-loop"),
        GuardKind::VerifyOnDone => Some("completion-gate"),
        // `forge precommit` is a commit gate with no hook entry: nothing to toggle.
        GuardKind::PrecommitGate => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedOverride {
    pub id: String,
    pub requested: GuardMode,
    pub kept: GuardMode,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardPolicy {
    modes: BTreeMap<String, GuardMode>,
    rejected: Vec<RejectedOverride>,
    unknown: Vec<String>,
}

impl GuardPolicy {
    /// User settings set any mode. A project may only tighten what the user layer decided, so a
    /// repository cannot switch off the guard that protects the developer from it.
    pub fn resolve(
        registry: &GuardRegistry,
        user: &BTreeMap<String, GuardMode>,
        project: Option<&BTreeMap<String, GuardMode>>,
    ) -> Self {
        let mut policy = Self::default();
        for (id, mode) in user {
            if registry.contains(id) {
                policy.modes.insert(id.clone(), *mode);
            } else {
                policy.unknown.push(id.clone());
            }
        }
        for (id, requested) in project.into_iter().flatten() {
            if !registry.contains(id) {
                policy.unknown.push(id.clone());
                continue;
            }
            let kept = policy.mode(id);
            if *requested >= kept {
                policy.modes.insert(id.clone(), *requested);
            } else {
                policy.rejected.push(RejectedOverride {
                    id: id.clone(),
                    requested: *requested,
                    kept,
                });
            }
        }
        policy
    }

    pub fn mode(&self, id: &str) -> GuardMode {
        self.modes.get(id).copied().unwrap_or_default()
    }

    pub fn mode_for_kind(&self, kind: GuardKind) -> GuardMode {
        guard_id_for_kind(kind).map_or(GuardMode::Block, |id| self.mode(id))
    }

    pub fn rejected(&self) -> &[RejectedOverride] {
        &self.rejected
    }

    pub fn unknown_ids(&self) -> &[String] {
        &self.unknown
    }

    pub fn disabled_ids(&self) -> Vec<&str> {
        self.ids_with(|mode| mode == GuardMode::Off)
    }

    pub fn loosened_hard_guards(&self) -> Vec<&str> {
        self.modes
            .iter()
            .filter(|(id, mode)| HARD_GUARDS.contains(&id.as_str()) && **mode < GuardMode::Block)
            .map(|(id, _)| id.as_str())
            .collect()
    }

    fn ids_with(&self, keep: impl Fn(GuardMode) -> bool) -> Vec<&str> {
        self.modes
            .iter()
            .filter(|(_, mode)| keep(**mode))
            .map(|(id, _)| id.as_str())
            .collect()
    }

    /// `Warn` reports a block without stopping anything; `Off` replaces the verdict with an
    /// explicit disabled marker so the cockpit shows the gap instead of hiding it.
    pub fn apply(&self, result: GuardCheckResult) -> GuardCheckResult {
        match self.mode_for_kind(result.guard) {
            GuardMode::Block => result,
            GuardMode::Warn => match result.verdict {
                GuardVerdict::Block { reason } => GuardCheckResult {
                    verdict: GuardVerdict::Warn {
                        reason: format!("{reason} (warn mode: not enforced)"),
                    },
                    ..result
                },
                _ => result,
            },
            GuardMode::Off => disabled_result(result.guard),
        }
    }
}

pub fn disabled_result(guard: GuardKind) -> GuardCheckResult {
    GuardCheckResult {
        guard,
        verdict: GuardVerdict::Disabled {
            reason: "turned off in barq.forgekit_guards".to_string(),
        },
        detail: "guard skipped by user setting".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const MINI: &str = r#"{"hooks":{
      "PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"node","args":["${R}/run.mjs","--event","PreToolUse","${R}/protect-paths.sh"]}]}],
      "PostToolUse":[
        {"matcher":"Edit","hooks":[{"type":"command","command":"node","args":["${R}/run.mjs","--event","PostToolUse","${R}/cortex.sh","capture"]}]},
        {"matcher":"Read","hooks":[{"type":"command","command":"node","args":["${R}/run.mjs","--event","PostToolUse","${R}/cortex.sh","capture"]},
                                   {"type":"command","command":"node","args":["${R}/run.mjs","--event","PostToolUse","${R}/secret-redact.sh"]}]}]}}"#;

    fn registry() -> GuardRegistry {
        GuardRegistry::from_hooks_json(MINI).expect("mini registry")
    }

    fn modes(entries: &[(&str, GuardMode)]) -> BTreeMap<String, GuardMode> {
        entries
            .iter()
            .map(|(id, mode)| (id.to_string(), *mode))
            .collect()
    }

    fn block(guard: GuardKind) -> GuardCheckResult {
        GuardCheckResult {
            guard,
            verdict: GuardVerdict::Block {
                reason: "x".to_string(),
            },
            detail: String::new(),
        }
    }

    #[test]
    fn ids_come_from_script_and_argument_and_dedupe() {
        let ids: Vec<_> = registry()
            .guards
            .into_iter()
            .map(|guard| guard.id)
            .collect();
        assert_eq!(ids, ["protect-paths", "cortex:capture", "secret-redact"]);
    }

    #[test]
    fn hard_guards_are_flagged() {
        let registry = registry();
        assert!(registry.guards[0].hard);
        assert!(!registry.guards[2].hard);
    }

    #[test]
    fn unset_guards_default_to_block() {
        let policy = GuardPolicy::resolve(&registry(), &BTreeMap::new(), None);
        assert_eq!(policy.mode("protect-paths"), GuardMode::Block);
        assert_eq!(policy.mode("not-a-guard"), GuardMode::Block);
    }

    #[test]
    fn off_replaces_the_verdict_with_a_disabled_marker() {
        let user = modes(&[("protect-paths", GuardMode::Off)]);
        let policy = GuardPolicy::resolve(&registry(), &user, None);
        let applied = policy.apply(block(GuardKind::ProtectPaths));
        assert!(matches!(applied.verdict, GuardVerdict::Disabled { .. }));
        assert!(!applied.is_blocked());
        assert_eq!(policy.disabled_ids(), ["protect-paths"]);
    }

    #[test]
    fn warn_downgrades_a_block_but_keeps_the_reason() {
        let user = modes(&[("secret-redact", GuardMode::Warn)]);
        let policy = GuardPolicy::resolve(&registry(), &user, None);
        let applied = policy.apply(block(GuardKind::SecretScan));
        match applied.verdict {
            GuardVerdict::Warn { reason } => assert!(reason.starts_with('x'), "{reason}"),
            other => panic!("expected warn, got {other:?}"),
        }
    }

    #[test]
    fn project_cannot_loosen_a_hard_guard_but_can_tighten() {
        let user = modes(&[("secret-redact", GuardMode::Warn)]);
        let project = modes(&[
            ("protect-paths", GuardMode::Off),
            ("secret-redact", GuardMode::Block),
        ]);
        let policy = GuardPolicy::resolve(&registry(), &user, Some(&project));
        assert_eq!(policy.mode("protect-paths"), GuardMode::Block);
        assert_eq!(policy.mode("secret-redact"), GuardMode::Block);
        assert_eq!(
            policy.rejected(),
            [RejectedOverride {
                id: "protect-paths".to_string(),
                requested: GuardMode::Off,
                kept: GuardMode::Block,
            }]
        );
    }

    #[test]
    fn loosening_a_hard_guard_in_user_settings_is_reported() {
        let user = modes(&[("protect-paths", GuardMode::Warn)]);
        let policy = GuardPolicy::resolve(&registry(), &user, None);
        assert_eq!(policy.loosened_hard_guards(), ["protect-paths"]);
    }

    #[test]
    fn unknown_ids_are_reported_not_applied() {
        let user = modes(&[("typo-guard", GuardMode::Off)]);
        let policy = GuardPolicy::resolve(&registry(), &user, None);
        assert_eq!(policy.unknown_ids(), ["typo-guard"]);
        assert!(policy.disabled_ids().is_empty());
    }

    #[test]
    fn precommit_has_no_toggle() {
        assert_eq!(guard_id_for_kind(GuardKind::PrecommitGate), None);
    }

    fn planted_secret_repo() -> tempfile::TempDir {
        let repo = tempfile::TempDir::new().expect("temp repo");
        // Built at runtime so the source never holds a key-shaped literal (same as barq_memory).
        let planted = ["token=sk-ant-", "api03-1234567890"].concat();
        std::fs::write(repo.path().join("leak.rs"), planted).expect("write");
        repo
    }

    fn sweep(repo: &Path, user: &[(&str, GuardMode)]) -> Vec<GuardCheckResult> {
        let policy = GuardPolicy::resolve(&registry(), &modes(user), None);
        crate::guards::run_local_guard_sweep(repo, &[PathBuf::from("leak.rs")], &policy)
    }

    #[test]
    fn sweep_blocks_a_planted_secret_by_default() {
        let repo = planted_secret_repo();
        assert!(sweep(repo.path(), &[]).iter().any(|r| r.is_blocked()));
    }

    #[test]
    fn sweep_skips_a_guard_that_is_off_and_says_so() {
        let repo = planted_secret_repo();
        let results = sweep(repo.path(), &[("secret-redact", GuardMode::Off)]);
        assert!(!results.iter().any(|r| r.is_blocked()));
        assert!(results.iter().any(|r| r.guard == GuardKind::SecretScan
            && matches!(r.verdict, GuardVerdict::Disabled { .. })));
    }

    #[test]
    fn a_protect_paths_guard_in_warn_mode_still_lets_the_secret_scan_run() {
        let repo = planted_secret_repo();
        let hook = PathBuf::from(".git/hooks/pre-commit");
        let planted = std::fs::read_to_string(repo.path().join("leak.rs")).expect("read");
        std::fs::create_dir_all(repo.path().join(".git/hooks")).expect("dirs");
        std::fs::write(repo.path().join(&hook), planted).expect("write");
        let run = |user: &[(&str, GuardMode)]| {
            let policy = GuardPolicy::resolve(&registry(), &modes(user), None);
            crate::guards::run_local_guard_sweep(repo.path(), std::slice::from_ref(&hook), &policy)
        };

        let enforced = run(&[]);
        assert!(
            enforced
                .iter()
                .any(|r| r.guard == GuardKind::ProtectPaths && r.is_blocked())
        );
        assert!(
            !enforced.iter().any(|r| r.guard == GuardKind::SecretScan),
            "a path that is refused outright is never scanned"
        );

        let relaxed = run(&[("protect-paths", GuardMode::Warn)]);
        assert!(
            !relaxed
                .iter()
                .any(|r| r.guard == GuardKind::ProtectPaths && r.is_blocked())
        );
        assert!(
            relaxed
                .iter()
                .any(|r| r.guard == GuardKind::SecretScan && r.is_blocked()),
            "the write is allowed, so the secret in it must still block"
        );
    }

    #[test]
    fn sweep_in_warn_mode_reports_without_blocking() {
        let repo = planted_secret_repo();
        let results = sweep(repo.path(), &[("secret-redact", GuardMode::Warn)]);
        assert!(!results.iter().any(|r| r.is_blocked()));
        assert!(
            results
                .iter()
                .any(|r| matches!(r.verdict, GuardVerdict::Warn { .. }))
        );
    }

    #[test]
    fn real_bundle_lists_all_twenty_four_hook_commands_and_the_hard_four() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/forgekit");
        let registry = GuardRegistry::load(&dir).expect("bundled registry");
        let raw = std::fs::read_to_string(dir.join("hooks/hooks.json")).expect("hooks.json");
        let wirings = raw.matches("\"--event\"").count();
        assert_eq!(wirings, 24, "bundle wires 24 hook commands");
        assert_eq!(registry.guards.len(), 23, "cortex:capture is wired twice");
        for hard in HARD_GUARDS {
            assert!(
                registry.contains(hard),
                "hard guard {hard} missing from bundle"
            );
        }
        for kind in [
            GuardKind::Preflight,
            GuardKind::Substrate,
            GuardKind::Impact,
            GuardKind::SecretScan,
            GuardKind::ProtectPaths,
            GuardKind::DoomLoop,
            GuardKind::VerifyOnDone,
        ] {
            let id = guard_id_for_kind(kind).expect("mapped");
            assert!(registry.contains(id), "{kind:?} maps to missing guard {id}");
        }
    }
}
