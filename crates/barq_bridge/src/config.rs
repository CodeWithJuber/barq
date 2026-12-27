use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConfiguredProvider {
    #[default]
    Anthropic,
    OpenAi,
    Local,
}

impl ConfiguredProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Local => "local",
        }
    }

    pub fn default_endpoint(self) -> &'static str {
        match self {
            Self::Anthropic => "https://api.anthropic.com",
            Self::OpenAi => "https://api.openai.com",
            Self::Local => "http://127.0.0.1:8080",
        }
    }

    pub fn default_account(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic_api_key",
            Self::OpenAi => "openai_api_key",
            Self::Local => "local_api_key",
        }
    }

    pub fn default_model_id(self) -> &'static str {
        match self {
            Self::Anthropic => "claude-sonnet-4-20250514",
            Self::OpenAi => "gpt-4.1-mini",
            Self::Local => "qwen3-32b-local",
        }
    }
}

fn default_keychain_service() -> String {
    "barq".to_string()
}

fn default_model_id() -> String {
    ConfiguredProvider::Anthropic.default_model_id().to_string()
}

fn default_stream_chunk_chars() -> usize {
    64
}

pub const DEFAULT_MIZAN_SERVER_URL: &str = "https://mizan.jubershaikh.com";

fn default_mizan_enabled() -> bool {
    true
}

fn default_mizan_server_url() -> Option<String> {
    Some(DEFAULT_MIZAN_SERVER_URL.to_string())
}

fn default_mizan_account() -> String {
    "mizan_api_key".to_string()
}

fn default_mizan_health_timeout_ms() -> u64 {
    3_000
}

fn default_mizan_request_timeout_ms() -> u64 {
    30_000
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum MizanMode {
    Auto,
    AutoEdits,
    #[default]
    Ask,
    Plan,
}

impl MizanMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::AutoEdits => "auto_edits",
            Self::Ask => "ask",
            Self::Plan => "plan",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::AutoEdits => "Auto Edits",
            Self::Ask => "Ask",
            Self::Plan => "Plan",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Auto => "Execute tools and edits automatically within Tadbir guardrails.",
            Self::AutoEdits => {
                "Auto-approve file edits while prompting before external/destructive tools."
            }
            Self::Ask => "Prompt for permission on held tools before execution.",
            Self::Plan => "Read-only planning and analysis without mutating the workspace.",
        }
    }

    pub fn parse_mode_id(raw: &str) -> Option<Self> {
        match raw.trim() {
            "auto" => Some(Self::Auto),
            "auto_edits" => Some(Self::AutoEdits),
            "ask" => Some(Self::Ask),
            "plan" => Some(Self::Plan),
            _ => None,
        }
    }

    pub fn all() -> [Self; 4] {
        [Self::Auto, Self::AutoEdits, Self::Ask, Self::Plan]
    }

    fn permissiveness(self) -> u8 {
        match self {
            Self::Plan => 0,
            Self::Ask => 1,
            Self::AutoEdits => 2,
            Self::Auto => 3,
        }
    }

    /// Returns the less permissive of `self` and `ceiling`.
    pub fn restricted_to(self, ceiling: Self) -> Self {
        if self.permissiveness() <= ceiling.permissiveness() {
            self
        } else {
            ceiling
        }
    }
}

/// What the harness adds to each coding turn on its own.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HarnessConfig {
    /// Put the ForgeKit handoff and Hikmah recall in front of every coding turn.
    #[serde(default = "default_auto_inject")]
    pub auto_inject: bool,
    /// Guards the developer set to anything but `block`, by id (`warn` or `off`).
    #[serde(default)]
    pub guard_modes: BTreeMap<String, String>,
    /// Estimated-token ceiling for the first turn's injected block; later turns get 3/8 of it.
    #[serde(default = "default_inject_cap")]
    pub inject_cap: u32,
}

fn default_auto_inject() -> bool {
    true
}

fn default_inject_cap() -> u32 {
    crate::harness_context::DEFAULT_INJECT_CAP
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            auto_inject: default_auto_inject(),
            guard_modes: BTreeMap::new(),
            inject_cap: default_inject_cap(),
        }
    }
}

/// Out-of-process Mizan backend configuration (server mode first).
/// API keys are NEVER persisted here; secrets are read at runtime from OS keychain or encrypted vault.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MizanConfig {
    #[serde(default = "default_mizan_enabled")]
    pub enabled: bool,
    #[serde(default = "default_mizan_server_url")]
    pub server_url: Option<String>,
    #[serde(default = "default_keychain_service")]
    pub keychain_service: String,
    #[serde(default = "default_mizan_account")]
    pub keychain_account: String,
    #[serde(default)]
    pub vault_path: Option<PathBuf>,
    #[serde(default)]
    pub default_mode: MizanMode,
    /// Model id new threads start on. `None` leaves the choice to the server. Never read from a
    /// file: `.barq/bridge.json` comes with the project, and a model costs the user money.
    #[serde(skip)]
    pub default_model: Option<String>,
    #[serde(default = "default_mizan_health_timeout_ms")]
    pub health_timeout_ms: u64,
    #[serde(default = "default_mizan_request_timeout_ms")]
    pub request_timeout_ms: u64,
}

impl Default for MizanConfig {
    fn default() -> Self {
        Self {
            enabled: default_mizan_enabled(),
            server_url: default_mizan_server_url(),
            keychain_service: default_keychain_service(),
            keychain_account: default_mizan_account(),
            vault_path: None,
            default_mode: MizanMode::Ask,
            default_model: None,
            health_timeout_ms: default_mizan_health_timeout_ms(),
            request_timeout_ms: default_mizan_request_timeout_ms(),
        }
    }
}

/// Model & credential configuration for real non-slash ACP prompt dispatch.
/// Secrets are NEVER stored here; API keys are read at runtime from OS keychain or encrypted vault.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelDispatchConfig {
    #[serde(default)]
    pub provider: ConfiguredProvider,
    #[serde(default = "default_model_id")]
    pub model_id: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default = "default_keychain_service")]
    pub keychain_service: String,
    #[serde(default)]
    pub keychain_account: Option<String>,
    #[serde(default)]
    pub vault_path: Option<PathBuf>,
    #[serde(default)]
    pub air_gapped: bool,
    #[serde(default = "default_stream_chunk_chars")]
    pub stream_chunk_chars: usize,
}

impl Default for ModelDispatchConfig {
    fn default() -> Self {
        Self {
            provider: ConfiguredProvider::Anthropic,
            model_id: default_model_id(),
            endpoint: None,
            keychain_service: default_keychain_service(),
            keychain_account: None,
            vault_path: None,
            air_gapped: false,
            stream_chunk_chars: default_stream_chunk_chars(),
        }
    }
}

impl ModelDispatchConfig {
    pub fn resolved_endpoint(&self) -> &str {
        self.endpoint
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| self.provider.default_endpoint())
    }

    pub fn resolved_account(&self) -> &str {
        self.keychain_account
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| self.provider.default_account())
    }

    pub fn resolved_model_id(&self) -> &str {
        let trimmed = self.model_id.trim();
        if trimmed.is_empty() {
            self.provider.default_model_id()
        } else {
            trimmed
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubprocessKind {
    ForgeKitMcp,
    ConnectorHubMcp,
    MizanAgent,
    CustomMcp,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubprocessSpec {
    pub id: String,
    pub kind: SubprocessKind,
    pub command: String,
    pub args: Vec<String>,
    pub working_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub enabled: bool,
    pub auto_restart: bool,
    pub startup_timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeConfig {
    pub repo_root: PathBuf,
    pub pin_store_path: PathBuf,
    pub subprocesses: Vec<SubprocessSpec>,
    #[serde(default)]
    pub model: ModelDispatchConfig,
    #[serde(default)]
    pub mizan: MizanConfig,
    /// Spend caps the daemon enforces; the UI reads the same values from `barq.budget_*` settings.
    #[serde(default)]
    pub budget: barq_router::BudgetCaps,
    #[serde(default)]
    pub harness: HarnessConfig,
}

impl BridgeConfig {
    pub fn default_for_repo(repo_root: impl Into<PathBuf>) -> Self {
        let root = repo_root.into();
        let pin_store_path = root.join(".barq").join("mcp-pins.json");
        let (forge_command, forge_args) = resolve_forge_cortex_launch(&root);

        let subprocesses = vec![
            SubprocessSpec {
                id: "forge-cortex".to_string(),
                kind: SubprocessKind::ForgeKitMcp,
                command: forge_command,
                args: forge_args,
                working_dir: root.clone(),
                env: BTreeMap::new(),
                enabled: true,
                auto_restart: true,
                startup_timeout_ms: 8000,
            },
            SubprocessSpec {
                id: "connector-hub".to_string(),
                kind: SubprocessKind::ConnectorHubMcp,
                command: "connector-hub".to_string(),
                args: vec!["mcp".to_string()],
                working_dir: root.clone(),
                env: BTreeMap::new(),
                enabled: true,
                auto_restart: true,
                startup_timeout_ms: 8000,
            },
            SubprocessSpec {
                id: "mizan".to_string(),
                kind: SubprocessKind::MizanAgent,
                command: "mizan".to_string(),
                args: vec!["serve".to_string()],
                working_dir: root.clone(),
                env: BTreeMap::new(),
                // Out-of-process optional boundary: enabled when installed on PATH or configured explicitly.
                enabled: false,
                auto_restart: false,
                startup_timeout_ms: 10_000,
            },
        ];

        Self {
            repo_root: root,
            pin_store_path,
            subprocesses,
            model: ModelDispatchConfig::default(),
            mizan: MizanConfig::default(),
            budget: barq_router::BudgetCaps::default(),
            harness: HarnessConfig::default(),
        }
    }
}

fn resolve_forge_cortex_launch(repo_root: &Path) -> (String, Vec<String>) {
    if let Some(cli_js) = find_bundled_forgekit_cli(repo_root)
        && let Some(node_bin) = find_node_binary()
    {
        return (
            node_bin.to_string_lossy().into_owned(),
            vec![
                cli_js.to_string_lossy().into_owned(),
                "cortex-mcp".to_string(),
            ],
        );
    }
    ("forge".to_string(), vec!["cortex-mcp".to_string()])
}

fn find_bundled_forgekit_cli(repo_root: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(explicit) = std::env::var("BARQ_FORGEKIT_DIR") {
        candidates.push(PathBuf::from(explicit));
    }
    if let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_dir) = exe_path.parent()
    {
        candidates.push(exe_dir.join("../Resources/forgekit"));
        candidates.push(exe_dir.join("resources/forgekit"));
        candidates.push(exe_dir.join("forgekit"));
    }
    candidates.push(repo_root.join("resources/forgekit"));
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("resources/forgekit"));
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources/forgekit"));

    for dir in candidates {
        let cli_js = dir.join("src").join("cli.js");
        if cli_js.is_file() {
            return Some(cli_js.canonicalize().unwrap_or(cli_js));
        }
    }
    None
}

fn find_node_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("BARQ_NODE_BIN") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    let path_var = std::env::var_os("PATH")?;
    let binary_name = if cfg!(windows) { "node.exe" } else { "node" };
    for entry in std::env::split_paths(&path_var) {
        let candidate = entry.join(binary_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
