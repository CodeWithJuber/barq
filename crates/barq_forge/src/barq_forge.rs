pub mod catalog;
pub mod client;
pub mod cortex;
pub mod error;
pub mod guard_policy;
pub mod guards;
pub mod onboarding;
pub mod registry;

pub use barq_bridge::{DestructiveGateResult, DestructiveRiskCategory, evaluate_destructive_gate};
pub use catalog::{ForgeCatalog, ForgeCatalogEntry, discover_forge_catalog};
pub use client::{
    ForgeBinaryResolution, ForgeClient, ForgeDiscoveryOptions, ForgeDoctorItem, ForgeDoctorReport,
    ForgeInitSyncReport, ForgeVersionManifest, MANAGED_NODE_VERSION, bundled_forgekit_version,
    compute_directory_sha256, managed_node_binary_candidates, parse_doctor_json_value,
    resolve_bundled_forgekit_dir, resolve_node_binary,
};
pub use cortex::{
    CortexProbeSummary, CortexToolSummary, FORGE_CORTEX_SERVER_ID, ToolApprovalPolicy,
    build_cortex_subprocess_spec, classify_cortex_tool_policy, probe_and_pin_cortex,
};
pub use error::ForgeError;
pub use guard_policy::{
    GuardMode, GuardPolicy, GuardRegistry, GuardSpec, HARD_GUARDS, RejectedOverride,
    guard_id_for_kind,
};
pub use guards::{
    DoomLoopTracker, GuardCheckResult, GuardKind, GuardVerdict, run_impact_guard,
    run_local_guard_sweep, run_precommit_gate, run_preflight_guard, run_protect_paths,
    run_secret_scan, run_substrate_guard, run_verify_on_done,
};
pub use onboarding::{
    ForgeOnboardingStatus, apply_consented_onboarding, detect_workspace_onboarding,
};
pub use registry::{
    CORE_COMMANDS, ForgeCommandSpec, ForgeFlag, ForgeRegistry, PaletteMatch, SkillProfile,
    runs_without_forge_dir,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    fn repo_forgekit_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates dir")
            .parent()
            .expect("repo root")
            .join("resources")
            .join("forgekit")
    }

    fn resolve_test_node() -> PathBuf {
        resolve_node_binary(None, true).expect("Node >=22 must be available in test environment")
    }

    #[test]
    fn bundled_version_is_read_from_the_bundle_without_node() {
        let on_disk = ForgeVersionManifest::parse_from_dir(&repo_forgekit_dir())
            .expect("bundled VERSION parses");
        assert_eq!(
            bundled_forgekit_version().as_deref(),
            Some(on_disk.version.as_str())
        );
    }

    #[test]
    fn bundled_forgekit_manifest_and_sha256_verify_without_path_lookup() {
        let bundle_dir = repo_forgekit_dir();
        let node = resolve_test_node();
        let client = ForgeClient::discover_with_options(ForgeDiscoveryOptions {
            explicit_node: Some(node),
            explicit_resource_dir: Some(bundle_dir.clone()),
            allow_path_lookup: false,
        })
        .expect("discover bundled forgekit cleanly");

        let manifest = client.version_manifest().expect("bundled manifest");
        assert_eq!(manifest.package, "@codewithjuber/forgekit");
        assert_eq!(manifest.version, "2.7.0");
        assert_eq!(manifest.license, "MIT");
        client
            .verify_bundle_digest()
            .expect("bundled forgekit digest matches VERSION manifest");

        let nonexistent_dir = TempDir::new().expect("temp dir");
        let err = ForgeClient::discover_with_options(ForgeDiscoveryOptions {
            explicit_node: Some(nonexistent_dir.path().join("missing-node")),
            explicit_resource_dir: Some(bundle_dir),
            allow_path_lookup: false,
        })
        .expect_err("missing node without PATH fallback must fail loud");
        assert!(matches!(err, ForgeError::NodeRuntimeUnavailable { .. }));

        let empty_dir = TempDir::new().expect("empty dir");
        let missing_err = ForgeClient::discover_with_options(ForgeDiscoveryOptions {
            explicit_node: None,
            explicit_resource_dir: Some(empty_dir.path().to_path_buf()),
            allow_path_lookup: false,
        });
        assert!(missing_err.is_err());
    }

    #[tokio::test]
    async fn bundled_forgekit_doctor_json_and_fail_loud_invalid_command() {
        let bundle_dir = repo_forgekit_dir();
        let node = resolve_test_node();
        let client = ForgeClient::discover_with_options(ForgeDiscoveryOptions {
            explicit_node: Some(node),
            explicit_resource_dir: Some(bundle_dir),
            allow_path_lookup: false,
        })
        .expect("bundled forge client");

        let temp_repo = TempDir::new().expect("temp repo");
        std::fs::create_dir_all(temp_repo.path().join(".forge")).expect("create .forge");
        let report = client
            .doctor(temp_repo.path())
            .await
            .expect("doctor --json parses cleanly");
        assert_eq!(report.forgekit_version.as_deref(), Some("2.7.0"));
        assert!(report.node_version.is_some());
        assert!(!report.results.is_empty());

        let invalid = client
            .run(temp_repo.path(), "__nonexistent_forge_subcommand__", &[])
            .await;
        assert!(matches!(invalid, Err(ForgeError::CommandFailed { .. })));
    }

    #[tokio::test]
    async fn every_core_command_exists_in_the_bundled_registry() {
        let client = ForgeClient::discover_with_options(ForgeDiscoveryOptions {
            explicit_node: Some(resolve_test_node()),
            explicit_resource_dir: Some(repo_forgekit_dir()),
            allow_path_lookup: false,
        })
        .expect("bundled forge client");
        let registry = client.load_registry().await.expect("bundled registry");
        for name in CORE_COMMANDS {
            assert!(
                registry.get(name).is_some_and(|spec| !spec.is_labs()),
                "core command `{name}` is missing from the bundle; update CORE_COMMANDS"
            );
        }
    }

    #[tokio::test]
    async fn forge_cortex_mcp_pins_digest_and_classifies_read_only_vs_write_tools() {
        let bundle_dir = repo_forgekit_dir();
        let node = resolve_test_node();
        let client = ForgeClient::discover_with_options(ForgeDiscoveryOptions {
            explicit_node: Some(node),
            explicit_resource_dir: Some(bundle_dir),
            allow_path_lookup: false,
        })
        .expect("bundled forge client");

        let temp_repo = TempDir::new().expect("temp repo");
        let pin_path = temp_repo.path().join(".barq").join("mcp-pins.json");

        let first_probe = probe_and_pin_cortex(&client, temp_repo.path(), &pin_path)
            .await
            .expect("first cortex probe succeeds");
        assert_eq!(first_probe.server_id, FORGE_CORTEX_SERVER_ID);
        assert_eq!(first_probe.verdict, "pinned_new");
        assert!(
            first_probe
                .tools
                .iter()
                .any(|tool| tool.name == "substrate_check"
                    && tool.approval_policy == ToolApprovalPolicy::AutoApproveReadOnly),
            "expected substrate_check to be registered and auto-approved read-only: {:?}",
            first_probe.tools
        );
        assert!(
            first_probe
                .tools
                .iter()
                .any(|tool| tool.name == "forge_remember"
                    && tool.approval_policy == ToolApprovalPolicy::RequireApprovalWrite)
        );
        assert!(
            first_probe
                .tools
                .iter()
                .any(|tool| tool.name == "forge_ledger_ratify"
                    && tool.approval_policy == ToolApprovalPolicy::RequireApprovalWrite)
        );

        let second_probe = probe_and_pin_cortex(&client, temp_repo.path(), &pin_path)
            .await
            .expect("second cortex probe matches pin");
        assert_eq!(second_probe.verdict, "matched");
        assert_eq!(second_probe.digest_sha256, first_probe.digest_sha256);
    }

    #[test]
    fn onboarding_detects_missing_forge_without_writes_and_flags_agents_md_shadowing() {
        let temp = TempDir::new().expect("temp workspace");
        let parent_dir = temp.path();
        let workspace_dir = parent_dir.join("child-project");
        std::fs::create_dir_all(&workspace_dir).expect("mkdir child");

        // Case 1: Clean workspace without .forge/ -> consent_required=true and zero writes.
        std::fs::write(parent_dir.join("AGENTS.md"), "parent rules\n").expect("write parent");
        std::fs::write(workspace_dir.join("AGENTS.md"), "child rules\n").expect("write child");
        std::fs::write(workspace_dir.join("CLAUDE.md"), "claude rules\n").expect("write claude");

        let uninitialized = detect_workspace_onboarding(&workspace_dir);
        assert!(!uninitialized.forge_dir_present);
        assert!(uninitialized.consent_required);
        assert!(uninitialized.agents_md_present);
        assert!(uninitialized.claude_md_present);
        assert!(
            uninitialized
                .shadow_warnings
                .iter()
                .any(|warn| warn.contains("AGENTS.md")),
            "expected AGENTS.md shadow warning, got {:?}",
            uninitialized.shadow_warnings
        );
        assert!(!workspace_dir.join(".forge").exists());

        // Case 2: Initialized .forge/ directory -> consent_required=false.
        std::fs::create_dir_all(workspace_dir.join(".forge")).expect("mkdir .forge");
        let initialized = detect_workspace_onboarding(&workspace_dir);
        assert!(initialized.forge_dir_present);
        assert!(!initialized.consent_required);
    }

    #[tokio::test]
    async fn guards_enforce_secret_protect_paths_doom_loop_and_catalog_discovers_skills_crew() {
        let temp_dir = TempDir::new().expect("temp repo");
        let secret_hit = run_secret_scan("token=sk-ant-api03-1234567890", "src/lib.rs");
        assert!(secret_hit.is_blocked());
        assert_eq!(secret_hit.guard, GuardKind::SecretScan);

        let clean_hit = run_secret_scan("pub fn ok() -> usize { 42 }", "src/lib.rs");
        assert!(!clean_hit.is_blocked());

        let hook_block = run_protect_paths(temp_dir.path(), Path::new(".git/hooks/pre-commit"));
        assert!(hook_block.is_blocked());
        assert_eq!(hook_block.guard, GuardKind::ProtectPaths);

        let escape_block = run_protect_paths(temp_dir.path(), Path::new("../../etc/passwd"));
        assert!(escape_block.is_blocked());

        let safe_path = run_protect_paths(temp_dir.path(), Path::new("src/main.rs"));
        assert!(!safe_path.is_blocked());

        let mut tracker = DoomLoopTracker::new(3);
        assert!(!tracker.record_error("E0308 mismatch").is_blocked());
        assert!(!tracker.record_error("E0308 mismatch").is_blocked());
        assert!(tracker.record_error("E0308 mismatch").is_blocked());
        tracker.reset();
        assert_eq!(tracker.consecutive_hits(), 0);

        let bundle_dir = repo_forgekit_dir();
        let catalog = discover_forge_catalog(&bundle_dir);
        assert!(
            !catalog.skills.is_empty(),
            "bundled skills should be discovered"
        );
        assert!(
            !catalog.crew.is_empty(),
            "bundled crew should be discovered"
        );
        assert!(
            !catalog.guards.is_empty(),
            "bundled guards should be discovered"
        );
        assert!(
            !catalog.commands.is_empty(),
            "bundled commands should be discovered"
        );

        let client = ForgeClient::discover_with_options(ForgeDiscoveryOptions {
            explicit_node: Some(resolve_test_node()),
            explicit_resource_dir: Some(bundle_dir),
            allow_path_lookup: false,
        })
        .expect("bundled client");

        // Uninitialized repo warns without silent writes
        let verify_warn = run_verify_on_done(&client, temp_dir.path()).await;
        assert!(matches!(verify_warn.verdict, GuardVerdict::Warn { .. }));
        assert!(!temp_dir.path().join(".forge").exists());
    }
}
