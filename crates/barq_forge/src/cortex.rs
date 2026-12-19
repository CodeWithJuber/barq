use crate::client::ForgeClient;
use crate::error::ForgeError;
use barq_bridge::mcp::McpStdioClient;
use barq_bridge::{DigestPinStore, SubprocessKind, SubprocessSpec};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const FORGE_CORTEX_SERVER_ID: &str = "forge-cortex";

const WRITE_OR_MUTATING_CORTEX_TOOLS: &[&str] = &[
    "forge_remember",
    "forge_diagnose",
    "forge_ledger_ratify",
    "forge_ledger_retract",
    "forge_tool_install",
    "forge_batch",
];

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolApprovalPolicy {
    AutoApproveReadOnly,
    RequireApprovalWrite,
}

/// Classifies Forge Cortex MCP tools into auto-approved read-only checks vs approval-gated writes.
pub fn classify_cortex_tool_policy(
    tool_name: &str,
    read_only_hint: Option<bool>,
) -> ToolApprovalPolicy {
    if WRITE_OR_MUTATING_CORTEX_TOOLS.contains(&tool_name) {
        return ToolApprovalPolicy::RequireApprovalWrite;
    }
    if matches!(read_only_hint, Some(false)) {
        return ToolApprovalPolicy::RequireApprovalWrite;
    }
    match tool_name {
        "cortex_lessons"
        | "cortex_status"
        | "preflight_check"
        | "route_task"
        | "assumption_gate"
        | "predict_impact"
        | "substrate_check"
        | "scope_files"
        | "forge_cost"
        | "forge_cache"
        | "forge_dash_data"
        | "forge_dash_summary"
        | "forge_brain"
        | "forge_ledger_query"
        | "forge_doctor"
        | "forge_provider_status"
        | "forge_evidence"
        | "forge_source_search"
        | "forge_source_read"
        | "forge_source_route"
        | "forge_table_aggregate"
        | "forge_memory_decide"
        | "forge_develop"
        | "forge_team_plan"
        | "forge_tool_find"
        | "collide_check"
        | "rank_code"
        | "dep_check"
        | "forge_mirror_get"
        | "forge_mirror_sql" => ToolApprovalPolicy::AutoApproveReadOnly,
        _ => ToolApprovalPolicy::RequireApprovalWrite,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CortexToolSummary {
    pub name: String,
    pub approval_policy: ToolApprovalPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CortexProbeSummary {
    pub server_id: String,
    pub digest_sha256: String,
    pub verdict: String,
    pub tools: Vec<CortexToolSummary>,
}

pub fn build_cortex_subprocess_spec(client: &ForgeClient, repo_root: &Path) -> SubprocessSpec {
    let (command, args) = client.command_and_args(&["cortex-mcp"]);
    SubprocessSpec {
        id: FORGE_CORTEX_SERVER_ID.to_string(),
        kind: SubprocessKind::ForgeKitMcp,
        command: command.to_string_lossy().into_owned(),
        args,
        working_dir: repo_root.to_path_buf(),
        env: BTreeMap::new(),
        enabled: true,
        auto_restart: true,
        startup_timeout_ms: 15_000,
    }
}

pub async fn probe_and_pin_cortex(
    client: &ForgeClient,
    repo_root: &Path,
    pin_store_path: &Path,
) -> Result<CortexProbeSummary, ForgeError> {
    let spec = build_cortex_subprocess_spec(client, repo_root);
    let mut pin_store = DigestPinStore::load(pin_store_path)?;
    let mut mcp_client = McpStdioClient::spawn_and_initialize(&spec).await?;
    let (descriptors, verdict) = mcp_client.list_tools_verified(&mut pin_store).await?;
    mcp_client.shutdown().await?;

    let (digest_sha256, verdict_label) = match verdict {
        barq_bridge::PinVerdict::PinnedNew {
            sha256,
            tool_count: _,
        } => (sha256, "pinned_new".to_string()),
        barq_bridge::PinVerdict::Matched {
            sha256,
            tool_count: _,
        } => (sha256, "matched".to_string()),
        barq_bridge::PinVerdict::Tampered { expected, actual } => {
            return Err(ForgeError::DigestTampering { expected, actual });
        }
    };

    let tools = descriptors
        .into_iter()
        .map(|tool| {
            let policy = classify_cortex_tool_policy(&tool.name, None);
            CortexToolSummary {
                name: tool.name,
                approval_policy: policy,
            }
        })
        .collect();

    Ok(CortexProbeSummary {
        server_id: FORGE_CORTEX_SERVER_ID.to_string(),
        digest_sha256,
        verdict: verdict_label,
        tools,
    })
}
