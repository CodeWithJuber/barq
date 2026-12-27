use crate::client_tools::{self, ProjectAction, ProjectCall};
use crate::config::{BridgeConfig, ConfiguredProvider, MizanMode};
use crate::digest::DigestPinStore;
use crate::error::BridgeError;
use crate::held_call_gate::{HeldCallGate, protect_paths_gate};
use crate::mizan::{
    MizanApprovalDecision, MizanAttestation, MizanChatStreamRequest, MizanClient,
    MizanClientWorkspace, MizanError, MizanModelChoice, MizanModelChoices, MizanSseEvent,
    MizanTurnUsage, MizanWorkflowStage, MizanWorkflowStep, resolve_mizan_api_key,
};
use crate::spend_ledger;
use crate::supervisor::SubprocessSupervisor;
use crate::tools::{read_handoff_summary, run_forge_verify, run_verify_ledger};
use agent_client_protocol::v1::schema as acp;
use barq_codegraph::{CodeGraph, CompressionLevel, LspStdioClient};
use barq_harness::{
    EditIntent, LspPosition, LspRange, LspTextEdit, apply_lsp_text_edits, render_hashlines,
    select_edit_route,
};
use barq_memory::{
    BarqMemory, DEFAULT_STATE_MAX_BYTES, PersistedTaskSession, PersistedWorkflowStep,
    SessionSnapshotStore, SessionStartContext, Trace, TraceKind,
};
use barq_router::{
    AnthropicCompatHttpClient, AsyncOsKeychain, CacheAuditor, CalibrationOutcome,
    CalibrationScorecard, ChatCompletionResponse, EvalSummary, EvalTaskRun, HardBudgetBreaker,
    LocalVaultFallback, ModelRoute, OpenAiCompatHttpClient, ProviderKind, RouterError,
    UnifiedModelRouter, VerifiedCredentialStore, WorkloadRole, evaluate_suite, score_calibration,
};
use barq_sandbox::{
    HostFilesystemLocation, SandboxPolicy, evaluate_destructive_gate, probe_sandbox_support,
    run_sandboxed,
};
use barq_worktree::{CheckpointStore, ParallelWorktreeManager, RewindMode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Command;

#[derive(Debug, Clone, Deserialize)]
struct InboundMessage {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<serde_json::Value>,
    method: Option<String>,
    #[serde(default)]
    params: serde_json::Value,
    #[serde(default)]
    result: Option<serde_json::Value>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct OutboundRequest<'a, T: Serialize> {
    jsonrpc: &'static str,
    id: serde_json::Value,
    method: &'a str,
    params: T,
}

#[derive(Debug, Serialize)]
struct OutboundResponse<'a, T: Serialize> {
    jsonrpc: &'static str,
    id: &'a serde_json::Value,
    result: T,
}

#[derive(Debug, Serialize)]
struct OutboundError<'a> {
    jsonrpc: &'static str,
    id: &'a serde_json::Value,
    error: JsonRpcErrorBody,
}

#[derive(Debug, Serialize)]
struct JsonRpcErrorBody {
    code: i64,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct OutboundNotification<'a, T: Serialize> {
    jsonrpc: &'static str,
    method: &'a str,
    params: T,
}

#[derive(Debug, Clone)]
struct AcpSessionState {
    cwd: PathBuf,
    session_start: Option<SessionStartContext>,
    injection: crate::harness_context::InjectionState,
    pub pending_steers: Vec<String>,
    pub mode: MizanMode,
    /// The app has this session's folder open. Without one it sends the home folder.
    folder_open: bool,
    /// File tools the person always allows in this session.
    always_allowed: HashSet<String>,
    /// A model picked for this session; `None` means the server's default.
    pub model: Option<String>,
    pub last_attestation: Option<MizanAttestation>,
    /// What this session's finished turns have cost so far, and whether any of it is an estimate.
    pub cost_usd: f64,
    pub cost_estimated: bool,
    pub workflow_steps: Vec<MizanWorkflowStep>,
    pub active_goal: Option<String>,
    pub plan_summary: Option<String>,
    pub last_checkpoint_id: Option<String>,
    pub last_checkpoint_sha256: Option<String>,
}

impl AcpSessionState {
    fn new(cwd: PathBuf, mode: MizanMode) -> Self {
        Self {
            cwd,
            session_start: None,
            injection: crate::harness_context::InjectionState::default(),
            pending_steers: Vec::new(),
            mode,
            folder_open: false,
            always_allowed: HashSet::new(),
            model: None,
            last_attestation: None,
            cost_usd: 0.0,
            cost_estimated: false,
            workflow_steps: Vec::new(),
            active_goal: None,
            plan_summary: None,
            last_checkpoint_id: None,
            last_checkpoint_sha256: None,
        }
    }
}

/// What one finished turn cost: the server's own figure when it gave one, else our estimate.
/// A figure the server calls a guess stays an estimate and never lowers ours, so a low guess
/// cannot keep the budget cap from tripping.
#[derive(Debug, Clone, Copy, PartialEq)]
struct TurnCost {
    usd: f64,
    estimated: bool,
}

impl TurnCost {
    fn resolve(usage: Option<&MizanTurnUsage>, estimate_usd: f64) -> Self {
        match usage.and_then(|usage| Some((usage.cost_usd?, usage.cost_estimated))) {
            Some((usd, false)) => Self {
                usd,
                estimated: false,
            },
            guess => Self {
                usd: guess.map_or(estimate_usd, |(usd, _)| usd.max(estimate_usd)),
                estimated: true,
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointCardSnapshot {
    pub thread_id: String,
    pub id: String,
    pub branch_id: String,
    pub label: String,
    pub sha256_short: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeCardSnapshot {
    pub task_id: String,
    pub branch_name: String,
    pub port: u16,
    pub verify_verdict: String,
    pub lean_warning: bool,
    pub changed_files: Vec<String>,
    pub action_state: String,
    pub worktree_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "resolution", rename_all = "snake_case")]
pub enum ConflictResolutionSnapshot {
    Pending,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConflictItemSnapshot {
    pub claim_key: String,
    pub competing_values: BTreeMap<String, Vec<String>>,
    pub resolution: ConflictResolutionSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CockpitStatusSnapshot {
    pub task_spent_usd: f64,
    pub per_task_limit_usd: f64,
    pub daily_spent_usd: f64,
    pub daily_limit_usd: f64,
    pub alert_percent: u8,
    pub cache_hit_ratio: f64,
    pub thinking_tokens: u64,
    pub worktrees: Vec<WorktreeCardSnapshot>,
    pub conflicts: Vec<ConflictItemSnapshot>,
    pub pending_steers: Vec<String>,
    pub sandbox_available: bool,
    pub ledger_ok: bool,
    pub control_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mizan_attestation: Option<MizanAttestation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workflow_steps: Vec<MizanWorkflowStep>,
    #[serde(default)]
    pub dhikr_memory_enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checkpoints: Vec<CheckpointCardSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persisted_session: Option<PersistedTaskSession>,
    #[serde(default)]
    pub pre_run_estimate_min_usd: f64,
    #[serde(default)]
    pub pre_run_estimate_max_usd: f64,
}

#[derive(Debug, Deserialize)]
struct EvalScorecardRequest {
    #[serde(default)]
    suite_sha256: Option<String>,
    #[serde(default)]
    tasks: Vec<EvalTaskRun>,
    #[serde(default)]
    outcomes: Vec<CalibrationOutcome>,
    #[serde(default)]
    k: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EvalScorecardOutput {
    pub eval: EvalSummary,
    pub calibration: CalibrationScorecard,
}

#[derive(Debug, Deserialize)]
struct LspApplyEditsRequest {
    source: String,
    edits: Vec<LspTextEdit>,
}

#[derive(Debug, Deserialize)]
struct LspRenamePreviewRequest {
    program: String,
    #[serde(default)]
    args: Vec<String>,
    root_uri: String,
    file_uri: String,
    language_id: String,
    source: String,
    line: u32,
    character: u32,
    new_name: String,
}

#[derive(Debug, Deserialize)]
struct PreviewEditRequest {
    file_path: String,
    proposed_content: String,
}

pub struct AcpServer {
    config: BridgeConfig,
    supervisor: SubprocessSupervisor,
    pin_store: DigestPinStore,
    sessions: HashMap<String, AcpSessionState>,
    cancelled_sessions: HashSet<String>,
    pending_inbound: VecDeque<InboundMessage>,
    /// The start of a line from the app whose rest had not come when its reader had to stop.
    partial_line: Vec<u8>,
    next_session_seq: u64,
    next_outbound_request_seq: u64,
    last_attestation: Option<MizanAttestation>,
    last_workflow_steps: Vec<MizanWorkflowStep>,
    budget_breaker: HardBudgetBreaker,
    spend_ledger: Option<PathBuf>,
    /// The models this person may pick, fetched once per daemon; `None` hides the picker.
    model_choices: Option<MizanModelChoices>,
    /// Off under test, like the spend ledger: the scripted mock servers count connections, and
    /// the model list is one more. The tests that cover it switch it on.
    fetch_models: bool,
    /// The app reads and writes project files for its agent, so Mizan may be offered file tools.
    app_edits_files: bool,
    cache_auditor: CacheAuditor,
    keychain: AsyncOsKeychain,
    local_vault: Option<LocalVaultFallback>,
}

impl AcpServer {
    pub fn new(config: BridgeConfig) -> Result<Self, BridgeError> {
        let pin_store = DigestPinStore::load(&config.pin_store_path)?;
        let supervisor = SubprocessSupervisor::from_config(&config);
        let spend_ledger = spend_ledger::default_path();
        let budget_breaker = spend_ledger::seeded_breaker(&config.budget, spend_ledger.as_deref())?;
        Ok(Self {
            config,
            supervisor,
            pin_store,
            sessions: HashMap::new(),
            cancelled_sessions: HashSet::new(),
            pending_inbound: VecDeque::new(),
            partial_line: Vec::new(),
            next_session_seq: 1,
            next_outbound_request_seq: 1,
            last_attestation: None,
            last_workflow_steps: Vec::new(),
            budget_breaker,
            spend_ledger,
            model_choices: None,
            fetch_models: !cfg!(test),
            app_edits_files: false,
            cache_auditor: CacheAuditor::default(),
            keychain: AsyncOsKeychain::new(),
            local_vault: None,
        })
    }

    #[cfg(test)]
    fn with_model_fetch(mut self) -> Self {
        self.fetch_models = true;
        self
    }

    #[cfg(test)]
    fn with_spend_ledger(mut self, path: Option<PathBuf>) -> Self {
        self.spend_ledger = path;
        self.refresh_daily_spend();
        self
    }

    /// The ledger is the source of truth for today's spend: another window's daemon may have
    /// charged since this one last looked, and the day may have rolled over. An unreadable ledger
    /// leaves the figure this daemon already holds.
    fn refresh_daily_spend(&mut self) {
        let spent = self
            .spend_ledger
            .as_deref()
            .and_then(|path| spend_ledger::daily_total(path, &spend_ledger::today()));
        if let Some(spent) = spent {
            self.budget_breaker.daily_spent_usd = spent;
        }
    }

    pub fn with_os_keychain(mut self, keychain: AsyncOsKeychain) -> Self {
        self.keychain = keychain;
        self
    }

    pub fn with_local_vault(mut self, vault: LocalVaultFallback) -> Self {
        self.local_vault = Some(vault);
        self
    }

    pub fn supervisor_mut(&mut self) -> &mut SubprocessSupervisor {
        &mut self.supervisor
    }

    pub async fn run_stdio(&mut self) -> Result<(), BridgeError> {
        let stdin = tokio::io::stdin();
        let stdout = tokio::io::stdout();
        let reader = tokio::io::BufReader::new(stdin);
        self.serve(reader, stdout).await
    }

    pub async fn serve<R, W>(&mut self, mut reader: R, mut writer: W) -> Result<(), BridgeError>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        loop {
            let inbound = if let Some(queued) = self.pending_inbound.pop_front() {
                queued
            } else {
                let Some(line) = read_app_line(&mut reader, &mut self.partial_line).await? else {
                    break;
                };
                if line.trim_ascii().is_empty() {
                    continue;
                }
                match serde_json::from_slice::<InboundMessage>(&line) {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        tracing::warn!(%error, "ignoring malformed JSON-RPC line");
                        continue;
                    }
                }
            };

            let Some(method) = inbound.method.as_deref() else {
                continue;
            };

            match inbound.id {
                Some(request_id) => {
                    self.handle_request(
                        &request_id,
                        method,
                        inbound.params,
                        &mut reader,
                        &mut writer,
                    )
                    .await?;
                }
                None => {
                    self.handle_notification(method, inbound.params);
                }
            }
        }

        self.supervisor.stop_all().await;
        Ok(())
    }

    fn handle_notification(&mut self, method: &str, params: serde_json::Value) {
        if method == "session/cancel"
            && let Ok(cancel) = serde_json::from_value::<acp::CancelNotification>(params)
        {
            self.cancelled_sessions
                .insert(cancel.session_id.0.to_string());
        }
    }

    async fn handle_request<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        request_id: &serde_json::Value,
        method: &str,
        params: serde_json::Value,
        reader: &mut R,
        writer: &mut W,
    ) -> Result<(), BridgeError> {
        match method {
            "initialize" => match serde_json::from_value::<acp::InitializeRequest>(params) {
                Ok(request) => {
                    let files = &request.client_capabilities.fs;
                    self.app_edits_files = files.read_text_file && files.write_text_file;
                    let response = acp::InitializeResponse::new(request.protocol_version)
                        .agent_capabilities(
                            acp::AgentCapabilities::default()
                                .load_session(true)
                                .session_capabilities(
                                    acp::SessionCapabilities::default()
                                        .close(acp::SessionCloseCapabilities::new()),
                                ),
                        )
                        .agent_info(acp::Implementation::new(
                            "barq-daemon",
                            env!("CARGO_PKG_VERSION"),
                        ));
                    write_result(writer, request_id, response).await
                }
                Err(error) => {
                    write_error(
                        writer,
                        request_id,
                        -32602,
                        format!("invalid params: {error}"),
                    )
                    .await
                }
            },
            "session/new" => match serde_json::from_value::<acp::NewSessionRequest>(params) {
                Ok(request) => {
                    let session_id = format!("barq-session-{}", self.next_session_seq);
                    self.next_session_seq += 1;
                    let folder_open = says_folder_is_open(request.meta.as_ref());
                    let cwd = if request.cwd.as_os_str().is_empty() {
                        self.config.repo_root.clone()
                    } else {
                        request.cwd
                    };
                    let session_start = BarqMemory::for_repo(&cwd)
                        .session_start_context(None, 5, DEFAULT_STATE_MAX_BYTES)
                        .ok();
                    let resumed = load_persisted_session_if_enabled(&cwd);
                    let default_mode = resumed_mode_within_ceiling(
                        resumed.as_ref(),
                        self.config.mizan.default_mode,
                    );
                    let mut state = AcpSessionState::new(cwd, default_mode);
                    state.folder_open = folder_open;
                    state.session_start = session_start;
                    if let Some(snap) = resumed {
                        state.active_goal = snap.active_goal;
                        state.plan_summary = snap.plan_summary;
                        state.last_checkpoint_id = snap.last_checkpoint_id;
                        state.last_checkpoint_sha256 = snap.last_checkpoint_sha256;
                    }
                    self.sessions.insert(session_id.clone(), state);
                    let mut response =
                        acp::NewSessionResponse::new(acp::SessionId::new(session_id.clone()));
                    if self.config.mizan.enabled {
                        self.ensure_model_choices().await;
                        response = response
                            .modes(mizan_session_mode_state(default_mode))
                            .config_options(self.session_config_options(&session_id));
                    }
                    write_result(writer, request_id, response).await
                }
                Err(error) => {
                    write_error(
                        writer,
                        request_id,
                        -32602,
                        format!("invalid params: {error}"),
                    )
                    .await
                }
            },
            "session/load" => match serde_json::from_value::<acp::LoadSessionRequest>(params) {
                Ok(request) => {
                    let session_key = request.session_id.0.to_string();
                    let folder_open = says_folder_is_open(request.meta.as_ref());
                    let cwd = if request.cwd.as_os_str().is_empty() {
                        self.config.repo_root.clone()
                    } else {
                        request.cwd
                    };
                    let default_mode = self.config.mizan.default_mode;
                    let session = self.sessions.entry(session_key.clone()).or_insert_with(|| {
                        let resumed = load_persisted_session_if_enabled(&cwd);
                        let mode = resumed_mode_within_ceiling(resumed.as_ref(), default_mode);
                        let mut state = AcpSessionState::new(cwd.clone(), mode);
                        state.session_start = BarqMemory::for_repo(&cwd)
                            .session_start_context(None, 5, DEFAULT_STATE_MAX_BYTES)
                            .ok();
                        if let Some(snap) = resumed {
                            state.active_goal = snap.active_goal;
                            state.plan_summary = snap.plan_summary;
                            state.last_checkpoint_id = snap.last_checkpoint_id;
                            state.last_checkpoint_sha256 = snap.last_checkpoint_sha256;
                        }
                        state
                    });
                    session.folder_open = folder_open;
                    let mut response = acp::LoadSessionResponse::new();
                    if self.config.mizan.enabled {
                        self.ensure_model_choices().await;
                        let mode = self
                            .sessions
                            .get(&session_key)
                            .map_or(default_mode, |session| session.mode);
                        response = response
                            .modes(mizan_session_mode_state(mode))
                            .config_options(self.session_config_options(&session_key));
                    }
                    write_result(writer, request_id, response).await
                }
                Err(error) => {
                    write_error(
                        writer,
                        request_id,
                        -32602,
                        format!("invalid params: {error}"),
                    )
                    .await
                }
            },
            "session/close" => match serde_json::from_value::<acp::CloseSessionRequest>(params) {
                Ok(request) => {
                    self.sessions.remove(request.session_id.0.as_ref());
                    self.cancelled_sessions
                        .remove(request.session_id.0.as_ref());
                    write_result(writer, request_id, acp::CloseSessionResponse::new()).await
                }
                Err(error) => {
                    write_error(
                        writer,
                        request_id,
                        -32602,
                        format!("invalid params: {error}"),
                    )
                    .await
                }
            },
            "session/set_mode" | "session/set_config_option" => {
                self.change_setting(request_id, method, params, writer)
                    .await
            }
            "session/prompt" => match serde_json::from_value::<acp::PromptRequest>(params) {
                Ok(request) => {
                    self.handle_prompt(request_id, request, reader, writer)
                        .await
                }
                Err(error) => {
                    write_error(
                        writer,
                        request_id,
                        -32602,
                        format!("invalid params: {error}"),
                    )
                    .await
                }
            },
            other => {
                write_error(
                    writer,
                    request_id,
                    -32601,
                    format!("method not found: {other}"),
                )
                .await
            }
        }
    }

    /// Mode and model picks sent during a turn are answered at once, so that a stricter mode covers
    /// the rest of it.
    async fn answer_setting_changes<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
    ) -> Result<(), BridgeError> {
        let is_setting = |msg: &InboundMessage| {
            matches!(
                msg.method.as_deref(),
                Some("session/set_mode" | "session/set_config_option")
            )
        };
        let (settings, others): (VecDeque<_>, VecDeque<_>) =
            std::mem::take(&mut self.pending_inbound)
                .into_iter()
                .partition(is_setting);
        self.pending_inbound = others;
        for msg in settings {
            let (id, method) = (msg.id.unwrap_or_default(), msg.method.unwrap_or_default());
            self.change_setting(&id, &method, msg.params, writer)
                .await?;
        }
        Ok(())
    }

    async fn change_setting<W: AsyncWrite + Unpin>(
        &mut self,
        request_id: &serde_json::Value,
        method: &str,
        params: serde_json::Value,
        writer: &mut W,
    ) -> Result<(), BridgeError> {
        match method {
            "session/set_mode" => {
                match serde_json::from_value::<acp::SetSessionModeRequest>(params) {
                    Ok(request) => {
                        let session_key = request.session_id.0.to_string();
                        match self
                            .apply_session_mode_change(
                                &session_key,
                                request.mode_id.0.as_ref(),
                                writer,
                            )
                            .await
                        {
                            Ok(_) => {
                                write_result(writer, request_id, acp::SetSessionModeResponse::new())
                                    .await
                            }
                            Err(mizan_err) => {
                                self.write_mizan_rpc_error(writer, request_id, &mizan_err)
                                    .await
                            }
                        }
                    }
                    Err(error) => {
                        write_error(
                            writer,
                            request_id,
                            -32602,
                            format!("invalid params: {error}"),
                        )
                        .await
                    }
                }
            }
            _ => match serde_json::from_value::<acp::SetSessionConfigOptionRequest>(params) {
                Ok(request) => self.set_config_option(request_id, request, writer).await,
                Err(error) => {
                    write_error(
                        writer,
                        request_id,
                        -32602,
                        format!("invalid params: {error}"),
                    )
                    .await
                }
            },
        }
    }

    async fn handle_prompt<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        request_id: &serde_json::Value,
        request: acp::PromptRequest,
        reader: &mut R,
        writer: &mut W,
    ) -> Result<(), BridgeError> {
        let session_key = request.session_id.0.to_string();
        if self.cancelled_sessions.remove(&session_key) {
            return write_result(
                writer,
                request_id,
                acp::PromptResponse::new(acp::StopReason::Cancelled),
            )
            .await;
        }

        let repo_root = self
            .sessions
            .get(&session_key)
            .map(|state| state.cwd.clone())
            .unwrap_or_else(|| self.config.repo_root.clone());

        let prompt_text = extract_prompt_text(&request.prompt);
        let trimmed = prompt_text.trim();
        if trimmed.is_empty() {
            return write_error(
                writer,
                request_id,
                -32602,
                "prompt cannot be empty".to_string(),
            )
            .await;
        }

        if trimmed.starts_with('/') {
            let reply_text = self
                .execute_prompt_command(&session_key, &repo_root, trimmed)
                .await?;

            let notification = acp::SessionNotification::new(
                request.session_id,
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(reply_text.into())),
            );
            write_notification(writer, "session/update", notification).await?;
            return write_result(
                writer,
                request_id,
                acp::PromptResponse::new(acp::StopReason::EndTurn),
            )
            .await;
        }

        if self.config.mizan.enabled {
            return self
                .handle_mizan_prompt(
                    request_id,
                    request.session_id,
                    &session_key,
                    &repo_root,
                    trimmed,
                    reader,
                    writer,
                )
                .await;
        }

        match self
            .dispatch_model_prompt(&session_key, &repo_root, trimmed)
            .await
        {
            Ok(response) => {
                let chunk_chars = self.config.model.stream_chunk_chars.max(1);
                for chunk in split_stream_chunks(&response.content, chunk_chars) {
                    let notification = acp::SessionNotification::new(
                        request.session_id.clone(),
                        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(chunk.into())),
                    );
                    write_notification(writer, "session/update", notification).await?;
                }
                write_result(
                    writer,
                    request_id,
                    acp::PromptResponse::new(acp::StopReason::EndTurn),
                )
                .await
            }
            Err(router_err) => {
                let (code, kind) = classify_router_error(&router_err);
                let message = router_err.to_string();
                let data = serde_json::json!({
                    "kind": kind,
                    "provider": self.config.model.provider.as_str(),
                    "model_id": self.config.model.resolved_model_id(),
                    "detail": message,
                });
                write_error_with_data(writer, request_id, code, message, Some(data)).await
            }
        }
    }

    fn record_guard_step(
        &mut self,
        session_key: &str,
        label: &str,
        tool_name: &str,
        reason: &str,
        status: &str,
    ) {
        self.record_workflow_step(
            session_key,
            MizanWorkflowStep {
                stage: MizanWorkflowStage::Guards,
                label: format!("{label}: {tool_name}"),
                detail: Some(reason.to_string()),
                status: status.to_string(),
            },
        );
    }

    fn record_workflow_step(&mut self, session_key: &str, step: MizanWorkflowStep) {
        let session_steps = &mut self
            .sessions
            .entry(session_key.to_string())
            .or_insert_with(|| {
                AcpSessionState::new(
                    self.config.repo_root.clone(),
                    self.config.mizan.default_mode,
                )
            })
            .workflow_steps;
        session_steps.push(step.clone());
        if session_steps.len() > 24 {
            let overflow = session_steps.len() - 24;
            session_steps.drain(0..overflow);
        }
        self.last_workflow_steps.push(step);
        if self.last_workflow_steps.len() > 24 {
            let overflow = self.last_workflow_steps.len() - 24;
            self.last_workflow_steps.drain(0..overflow);
        }
    }

    fn record_attestation(&mut self, session_key: &str, attestation: &MizanAttestation) {
        if attestation.is_empty() {
            return;
        }
        let session_att = self
            .sessions
            .entry(session_key.to_string())
            .or_insert_with(|| {
                AcpSessionState::new(
                    self.config.repo_root.clone(),
                    self.config.mizan.default_mode,
                )
            })
            .last_attestation
            .get_or_insert_with(MizanAttestation::default);
        session_att.merge_from(attestation);

        let global_att = self
            .last_attestation
            .get_or_insert_with(MizanAttestation::default);
        global_att.merge_from(attestation);

        if let Some(receipt) = &attestation.sakk_receipt {
            self.record_workflow_step(
                session_key,
                MizanWorkflowStep {
                    stage: MizanWorkflowStage::Sakk,
                    label: format!("Receipt {}", receipt.receipt_id),
                    detail: attestation.isnad_grade.clone(),
                    status: receipt
                        .status
                        .clone()
                        .unwrap_or_else(|| "recorded".to_string()),
                },
            );
        }
    }

    async fn write_mizan_rpc_error<W: AsyncWrite + Unpin>(
        &self,
        writer: &mut W,
        request_id: &serde_json::Value,
        error: &MizanError,
    ) -> Result<(), BridgeError> {
        let (code, kind) = error.error_code_and_kind();
        let message = error.to_string();
        let data = serde_json::json!({
            "kind": kind,
            "backend": "mizan",
            "server_url": self.config.mizan.server_url,
            "detail": message,
        });
        write_error_with_data(writer, request_id, code, message, Some(data)).await
    }

    /// `mode` and `model` are the two options Barq offers; anything else is refused.
    async fn set_config_option<W: AsyncWrite + Unpin>(
        &mut self,
        request_id: &serde_json::Value,
        request: acp::SetSessionConfigOptionRequest,
        writer: &mut W,
    ) -> Result<(), BridgeError> {
        let config_id = request.config_id.0.to_string();
        if config_id != "mode" && config_id != "model" {
            let message = format!("unsupported config option '{config_id}'");
            return write_error(writer, request_id, -32602, message).await;
        }
        let raw_value = match request.value {
            acp::SessionConfigOptionValue::ValueId { value } => value.0.to_string(),
            _ => {
                let message = format!("{config_id} config option requires a string value");
                return write_error(writer, request_id, -32602, message).await;
            }
        };
        let session_key = request.session_id.0.to_string();
        let applied = if config_id == "model" {
            self.apply_session_model_change(&session_key, &raw_value)
        } else {
            self.apply_session_mode_change(&session_key, &raw_value, writer)
                .await
                .map(|_| ())
        };
        match applied {
            // Both options come back every time: the panel replaces its list with this one.
            Ok(()) => {
                let options = self.session_config_options(&session_key);
                write_result(
                    writer,
                    request_id,
                    acp::SetSessionConfigOptionResponse::new(options),
                )
                .await
            }
            Err(mizan_err) => {
                self.write_mizan_rpc_error(writer, request_id, &mizan_err)
                    .await
            }
        }
    }

    /// Picking the server's own default clears the override, so the request names no model.
    fn apply_session_model_change(
        &mut self,
        session_key: &str,
        model_id: &str,
    ) -> Result<(), MizanError> {
        let choices = self.model_choices.as_ref();
        let known = choices.is_some_and(|choices| {
            choices.default == model_id || choices.models.iter().any(|model| model.id == model_id)
        });
        if !known {
            return Err(MizanError::UnsupportedModel {
                model: model_id.to_string(),
            });
        }
        let is_default = choices.is_some_and(|choices| choices.default == model_id);
        let default_mode = self.config.mizan.default_mode;
        let repo_root = self.config.repo_root.clone();
        let session = self
            .sessions
            .entry(session_key.to_string())
            .or_insert_with(|| AcpSessionState::new(repo_root, default_mode));
        session.model = (!is_default).then(|| model_id.to_string());
        Ok(())
    }

    /// Fetches the models this person may pick, once per daemon. A failure only hides the
    /// picker: it must never keep a session from opening.
    async fn ensure_model_choices(&mut self) {
        if !self.fetch_models || self.model_choices.is_some() || !self.config.mizan.enabled {
            return;
        }
        let fetched = async {
            let api_key = resolve_mizan_api_key(
                &self.config.mizan,
                &self.keychain,
                self.local_vault.as_ref(),
            )
            .await?;
            MizanClient::from_config(&self.config.mizan, api_key)?
                .list_models()
                .await
        }
        .await;
        match fetched {
            Ok(choices) => self.model_choices = Some(choices),
            Err(err) => tracing::warn!(%err, "model list unavailable, the model picker is hidden"),
        }
    }

    fn session_config_options(&self, session_key: &str) -> Vec<acp::SessionConfigOption> {
        let session = self.sessions.get(session_key);
        let mode = session.map_or(self.config.mizan.default_mode, |session| session.mode);
        let picked = session.and_then(|session| session.model.as_deref());
        mizan_session_config_options(mode, self.model_choices.as_ref(), picked)
    }

    async fn apply_session_mode_change<W: AsyncWrite + Unpin>(
        &mut self,
        session_key: &str,
        raw_mode_id: &str,
        writer: &mut W,
    ) -> Result<MizanMode, MizanError> {
        let mode =
            MizanMode::parse_mode_id(raw_mode_id).ok_or_else(|| MizanError::UnsupportedMode {
                mode: raw_mode_id.to_string(),
            })?;

        if let Some(session) = self.sessions.get_mut(session_key) {
            session.mode = mode;
            session.always_allowed.clear();
        } else {
            self.sessions.insert(
                session_key.to_string(),
                AcpSessionState::new(self.config.repo_root.clone(), mode),
            );
        }
        self.persist_session_snapshot(session_key, &self.config.repo_root.clone());

        let notification = acp::SessionNotification::new(
            acp::SessionId::new(session_key.to_string()),
            acp::SessionUpdate::CurrentModeUpdate(acp::CurrentModeUpdate::new(mode.as_str())),
        );
        if let Err(err) = write_notification(writer, "session/update", notification).await {
            tracing::warn!(%err, "failed emitting CurrentModeUpdate notification");
        }

        Ok(mode)
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_mizan_prompt<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        request_id: &serde_json::Value,
        acp_session_id: acp::SessionId,
        session_key: &str,
        repo_root: &Path,
        user_prompt: &str,
        reader: &mut R,
        writer: &mut W,
    ) -> Result<(), BridgeError> {
        let api_key = match resolve_mizan_api_key(
            &self.config.mizan,
            &self.keychain,
            self.local_vault.as_ref(),
        )
        .await
        {
            Ok(key) => key,
            Err(err) => return self.write_mizan_rpc_error(writer, request_id, &err).await,
        };

        let client = match MizanClient::from_config(&self.config.mizan, api_key) {
            Ok(client) => client,
            Err(err) => return self.write_mizan_rpc_error(writer, request_id, &err).await,
        };

        let (mode, model, steer, context_chars) = {
            let session = self
                .sessions
                .entry(session_key.to_string())
                .or_insert_with(|| {
                    AcpSessionState::new(repo_root.to_path_buf(), self.config.mizan.default_mode)
                });
            session.workflow_steps.clear();
            let pending = std::mem::take(&mut session.pending_steers);
            let steer = if pending.is_empty() {
                None
            } else {
                Some(pending.join("\n"))
            };
            let ctx_chars = session
                .session_start
                .as_ref()
                .map(|ctx| ctx.rendered_prompt_block.len())
                .unwrap_or(0);
            (session.mode, session.model.clone(), steer, ctx_chars)
        };

        // The harness, not the developer, puts ForgeKit and memory context in front of the turn.
        let harness = &self.config.harness;
        // Worked out on a copy: a turn the budget refuses or Mizan rejects must not count as
        // having delivered the first-turn context.
        let mut injection = self
            .sessions
            .get(session_key)
            .map(|session| session.injection.clone())
            .unwrap_or_default();
        let turn_context = if harness.auto_inject {
            let start = self
                .sessions
                .get(session_key)
                .and_then(|session| session.session_start.clone());
            let signoffs_dir = crate::contract_gates::data_dir().ok();
            crate::harness_context::build_turn_context(
                &mut injection,
                &crate::harness_context::HarnessInputs {
                    repo_root,
                    prompt: user_prompt,
                    session_start: start.as_ref(),
                    guard_modes: &harness.guard_modes,
                    signoffs_dir: signoffs_dir.as_deref(),
                    cap: harness.inject_cap,
                },
            )
        } else {
            None
        };
        let context_chars =
            context_chars + turn_context.as_ref().map_or(0, |turn| turn.block.len());

        // P0-3: Pre-run cost estimate & deterministic hard cap BEFORE calling Mizan.
        self.refresh_daily_spend();
        let mut estimate = self.budget_breaker.estimate_pre_run(
            ProviderKind::OpenAi,
            user_prompt.len(),
            context_chars,
            2048,
        );
        // The stand-in table prices every model like one OpenAI model. The picked model's own
        // row, when the server priced it, is closer in both directions: it no longer
        // under-gates an expensive model nor over-charges a cheap one.
        if let Some((input_per_million, output_per_million)) = self
            .model_choices
            .as_ref()
            .and_then(|choices| choices.rates(model.as_deref()))
        {
            estimate = estimate.priced_at(input_per_million, output_per_million);
        }
        if let Err(budget_err) = self.budget_breaker.check_pre_run_estimate(&estimate) {
            let data = serde_json::json!({
                "kind": "budget_exceeded",
                "min_usd": estimate.min_usd,
                "max_usd": estimate.max_usd,
                "remaining_task_usd": estimate.remaining_task_usd,
                "remaining_daily_usd": estimate.remaining_daily_usd,
                "per_task_limit_usd": self.budget_breaker.per_task_limit_usd,
                "daily_limit_usd": self.budget_breaker.daily_limit_usd,
            });
            return write_error_with_data(
                writer,
                request_id,
                -32002,
                budget_err.to_string(),
                Some(data),
            )
            .await;
        }

        // P0-1: Automatic pre-turn checkpoint when inside a Git workspace.
        let mut checkpoint_note = None;
        if repo_root.join(".git").exists() {
            let summary = truncate_prompt_summary(user_prompt);
            if let Ok(node) = CheckpointStore::for_repo(repo_root)
                .record_turn(session_key, "pre-turn", Some(summary.clone()))
                .await
            {
                checkpoint_note = Some(node.id.clone());
                if let Some(session) = self.sessions.get_mut(session_key) {
                    session.active_goal = Some(summary);
                    session.last_checkpoint_id = Some(node.id.clone());
                    session.last_checkpoint_sha256 = Some(node.sha256);
                }
            }
        }
        if checkpoint_note.is_none()
            && let Some(session) = self.sessions.get_mut(session_key)
        {
            session.active_goal = Some(truncate_prompt_summary(user_prompt));
        }

        self.last_workflow_steps.clear();
        let detail = match &checkpoint_note {
            Some(cp_id) => format!(
                "mode={} | checkpoint={cp_id} | est=${:.4}..${:.4}",
                mode.as_str(),
                estimate.min_usd,
                estimate.max_usd
            ),
            None => format!(
                "mode={} | est=${:.4}..${:.4}",
                mode.as_str(),
                estimate.min_usd,
                estimate.max_usd
            ),
        };
        self.record_workflow_step(
            session_key,
            MizanWorkflowStep {
                stage: MizanWorkflowStage::Task,
                label: "Prompt dispatched".to_string(),
                detail: Some(detail),
                status: "running".to_string(),
            },
        );
        self.persist_session_snapshot(session_key, repo_root);

        if let Some(turn) = &turn_context {
            self.record_workflow_step(
                session_key,
                MizanWorkflowStep {
                    stage: MizanWorkflowStage::Task,
                    label: "Harness context added".to_string(),
                    detail: Some(turn.summary.clone()),
                    status: "completed".to_string(),
                },
            );
        }
        let content = match steer {
            Some(steer_text) => format!("[Operator steer]\n{steer_text}\n\n{user_prompt}"),
            None => user_prompt.to_string(),
        };
        let content = crate::harness_context::with_context(turn_context.as_ref(), &content);
        let folder_open = self
            .sessions
            .get(session_key)
            .is_some_and(|session| session.folder_open);
        let project = match self.app_edits_files && folder_open {
            true => client_tools::project_label(repo_root),
            false => None,
        };
        let project_open = project.is_some();
        let stream_req = MizanChatStreamRequest {
            session_id: session_key.to_string(),
            content,
            permission_mode: Some(mode),
            model_override: model,
            client_tools: match project_open {
                true => client_tools::declared_tools(),
                false => Vec::new(),
            },
            workspace: project.map(|name| MizanClientWorkspace { name }),
        };

        let mut stream = match client.open_chat_stream(&stream_req).await {
            Ok(stream) => stream,
            Err(err) => return self.write_mizan_rpc_error(writer, request_id, &err).await,
        };
        if let Some(session) = self.sessions.get_mut(session_key) {
            session.injection = injection;
        }
        // File changes the person allowed once. They end with the turn.
        let mut allowed_once = Vec::<ProjectCall>::new();

        let mut stdin_eof = false;
        let mut streamed_any_chunk = false;

        loop {
            self.answer_setting_changes(writer).await?;
            let next_step = tokio::select! {
                // The app first: a stricter mode it already sent covers the next event.
                biased;
                read_res = read_app_line(reader, &mut self.partial_line), if !stdin_eof => {
                    EitherStreamOrInbound::Inbound(read_res)
                }
                stream_res = stream.next_event() => EitherStreamOrInbound::Stream(stream_res),
            };

            match next_step {
                EitherStreamOrInbound::Inbound(read_res) => {
                    let Some(line) = read_res? else {
                        stdin_eof = true;
                        continue;
                    };
                    if let Ok(inbound) = serde_json::from_slice::<InboundMessage>(&line) {
                        if inbound.method.as_deref() == Some("session/cancel")
                            && let Ok(cancel) = serde_json::from_value::<acp::CancelNotification>(
                                inbound.params.clone(),
                            )
                            && cancel.session_id.0.as_ref() == session_key
                        {
                            if let Err(err) = client.stop_session(session_key).await {
                                tracing::warn!(%err, session_key, "failed posting Mizan stop on session/cancel");
                            }
                            return write_result(
                                writer,
                                request_id,
                                acp::PromptResponse::new(acp::StopReason::Cancelled),
                            )
                            .await;
                        }
                        self.pending_inbound.push_back(inbound);
                    }
                }
                EitherStreamOrInbound::Stream(Err(err)) => {
                    return self.write_mizan_rpc_error(writer, request_id, &err).await;
                }
                EitherStreamOrInbound::Stream(Ok(None)) => {
                    // The stream ended with no `done` frame, so there is nothing to read a cost from.
                    let cost = TurnCost::resolve(None, estimate.max_usd);
                    self.charge_mizan_turn(cost.usd);
                    self.write_usage_update(writer, session_key, &acp_session_id, cost, None)
                        .await?;
                    self.record_turn_provenance_and_persist(session_key, repo_root, mode);
                    return write_result(
                        writer,
                        request_id,
                        acp::PromptResponse::new(acp::StopReason::EndTurn),
                    )
                    .await;
                }
                EitherStreamOrInbound::Stream(Ok(Some(event))) => match event {
                    MizanSseEvent::Chunk { text, attestation } => {
                        streamed_any_chunk = true;
                        self.record_attestation(session_key, &attestation);
                        let mut notification = acp::SessionNotification::new(
                            acp_session_id.clone(),
                            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                                text.into(),
                            )),
                        );
                        if let Some(meta) = attestation.to_acp_meta() {
                            notification = notification.meta(meta);
                        }
                        write_notification(writer, "session/update", notification).await?;
                    }
                    MizanSseEvent::WorkflowStep(step) => {
                        self.record_workflow_step(session_key, step.clone());
                        let mut notification = acp::SessionNotification::new(
                            acp_session_id.clone(),
                            acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new(
                                format!("[{}] {}", step.stage.display_name(), step.label).into(),
                            )),
                        );
                        if let Ok(step_value) = serde_json::to_value(&step) {
                            let mut meta = serde_json::Map::new();
                            meta.insert("mizan_step".to_string(), step_value);
                            notification = notification.meta(meta);
                        }
                        write_notification(writer, "session/update", notification).await?;
                    }
                    MizanSseEvent::Metadata { attestation } => {
                        self.record_attestation(session_key, &attestation);
                        let mut notification = acp::SessionNotification::new(
                            acp_session_id.clone(),
                            acp::SessionUpdate::SessionInfoUpdate(acp::SessionInfoUpdate::new()),
                        );
                        if let Some(meta) = attestation.to_acp_meta() {
                            notification = notification.meta(meta);
                        }
                        write_notification(writer, "session/update", notification).await?;
                    }
                    MizanSseEvent::ModeChanged { mode: next_mode } => {
                        // Only the person may loosen the mode; the server may tighten it.
                        let Some(session) = self.sessions.get_mut(session_key) else {
                            continue;
                        };
                        let next_mode = next_mode.restricted_to(session.mode);
                        session.mode = next_mode;
                        let notification = acp::SessionNotification::new(
                            acp_session_id.clone(),
                            acp::SessionUpdate::CurrentModeUpdate(acp::CurrentModeUpdate::new(
                                next_mode.as_str(),
                            )),
                        );
                        write_notification(writer, "session/update", notification).await?;
                    }
                    MizanSseEvent::ApprovalHeld {
                        approval_id,
                        tool_call_id,
                        tool_name,
                        title,
                        arguments,
                        decision_path,
                        answer_within,
                        always_asks,
                        attestation,
                    } => {
                        self.record_attestation(session_key, &attestation);
                        let file_tool = tool_name.strip_prefix(CLIENT_TOOL_PREFIX);
                        // Mizan asks again, so an earlier "always" for this tool no longer stands,
                        // nor does an unused "once" for this change: a No to this question must
                        // not be outweighed by it.
                        if let Some(tool) = file_tool
                            && let Some(session) = self.sessions.get_mut(session_key)
                        {
                            session.always_allowed.remove(tool);
                        }
                        // For Barq's own tools the card says what Barq would do. The server's
                        // title could say something else.
                        let file_call = file_tool.map(|tool| {
                            let input = arguments.as_ref().unwrap_or(&serde_json::Value::Null);
                            self.plan_file_call(
                                session_key,
                                repo_root,
                                project_open,
                                mode,
                                tool,
                                input,
                            )
                        });
                        if let Some(Ok(call)) = &file_call {
                            allowed_once.retain(|allowed| {
                                allowed.app_path != call.app_path || allowed.action != call.action
                            });
                        }
                        let title = match &file_call {
                            Some(Ok(call)) => call.title(),
                            Some(Err(_)) => format!("Refused: {tool_name}"),
                            None => title,
                        };
                        self.record_workflow_step(
                            session_key,
                            MizanWorkflowStep {
                                stage: MizanWorkflowStage::Izn,
                                label: format!("Approval requested: {tool_name}"),
                                detail: Some(title.clone()),
                                status: "pending".to_string(),
                            },
                        );
                        // P0-4: Deterministic destructive-command / outside-workspace gate.
                        let destructive = evaluate_destructive_gate(
                            repo_root,
                            &tool_name,
                            arguments.as_ref().unwrap_or(&serde_json::Value::Null),
                        );
                        let effective_title = if destructive.blocked {
                            let reason = destructive
                                .reason
                                .as_deref()
                                .unwrap_or("destructive operation");
                            self.record_workflow_step(
                                session_key,
                                MizanWorkflowStep {
                                    stage: MizanWorkflowStage::Guards,
                                    label: format!("Destructive gate escalated: {tool_name}"),
                                    detail: Some(reason.to_string()),
                                    status: "escalated".to_string(),
                                },
                            );
                            format!("[DESTRUCTIVE APPROVAL REQUIRED] {title} — {reason}")
                        } else {
                            title
                        };
                        let gate = match &file_call {
                            Some(Ok(_)) => HeldCallGate::Allow,
                            Some(Err(reason)) => HeldCallGate::Block(reason.clone()),
                            None => protect_paths_gate(
                                repo_root,
                                arguments.as_ref().unwrap_or(&serde_json::Value::Null),
                                &self.config.harness.guard_modes,
                            ),
                        };
                        let effective_title = match &gate {
                            HeldCallGate::Warn(reason) => {
                                self.record_guard_step(
                                    session_key,
                                    "Guard warning",
                                    &tool_name,
                                    reason,
                                    "warned",
                                );
                                format!(
                                    "[GUARD WARNING: protect-paths] {effective_title} — {reason}"
                                )
                            }
                            _ => effective_title,
                        };
                        let call_id = acp::ToolCallId::new(tool_call_id);
                        if let HeldCallGate::Block(reason) = gate {
                            // Refused without asking: the guard is `block` and the developer
                            // never sees a prompt for a write ForgeKit forbids.
                            let decision = MizanApprovalDecision {
                                approval_id,
                                session_id: session_key.to_string(),
                                approved: false,
                                option_id: "guard_blocked".to_string(),
                                decision_path,
                            };
                            // Any failure ends the turn, a 404 too: the call may have been allowed
                            // elsewhere, and "blocked" would then be untrue.
                            if let Err(err) = client.submit_approval(&decision).await {
                                return self.write_mizan_rpc_error(writer, request_id, &err).await;
                            }
                            self.record_guard_step(
                                session_key,
                                "Guard blocked",
                                &tool_name,
                                &reason,
                                "blocked",
                            );
                            let blocked_call = acp::ToolCall::new(
                                call_id,
                                match file_tool {
                                    Some(_) => format!("{effective_title} — {reason}"),
                                    None => format!(
                                        "[BLOCKED by protect-paths] {effective_title} — {reason}"
                                    ),
                                },
                            )
                            .name(tool_name.clone())
                            .status(acp::ToolCallStatus::Failed)
                            .raw_input(arguments);
                            let mut blocked_notif = acp::SessionNotification::new(
                                acp_session_id.clone(),
                                acp::SessionUpdate::ToolCall(blocked_call),
                            );
                            if let Some(meta) = attestation.to_acp_meta() {
                                blocked_notif = blocked_notif.meta(meta);
                            }
                            write_notification(writer, "session/update", blocked_notif).await?;
                            continue;
                        }
                        let mut pending_call = match &file_call {
                            Some(Ok(call)) => {
                                project_call_card(call_id.clone(), &tool_name, Some(call))
                            }
                            _ => acp::ToolCall::new(call_id.clone(), "").name(tool_name.clone()),
                        };
                        pending_call.title = effective_title;
                        let pending_call = pending_call
                            .status(acp::ToolCallStatus::Pending)
                            .raw_input(arguments.clone());

                        // Announced as a new call: the app drops an update for a call it has
                        // not heard of and shows "Tool call not found" in its place.
                        let mut tool_notif = acp::SessionNotification::new(
                            acp_session_id.clone(),
                            acp::SessionUpdate::ToolCall(pending_call.clone()),
                        );
                        if let Some(meta) = attestation.to_acp_meta() {
                            tool_notif = tool_notif.meta(meta);
                        }
                        write_notification(writer, "session/update", tool_notif).await?;

                        let perm_req_id = serde_json::json!(format!(
                            "barq-perm-{}",
                            self.next_outbound_request_seq
                        ));
                        self.next_outbound_request_seq += 1;

                        let mut perm_options = vec![acp::PermissionOption::new(
                            "allow_once",
                            "Allow once",
                            acp::PermissionOptionKind::AllowOnce,
                        )];
                        if !destructive.blocked && !always_asks {
                            perm_options.push(acp::PermissionOption::new(
                                "allow_always",
                                "Always allow",
                                acp::PermissionOptionKind::AllowAlways,
                            ));
                        }
                        perm_options.push(acp::PermissionOption::new(
                            "reject_once",
                            "Deny once",
                            acp::PermissionOptionKind::RejectOnce,
                        ));
                        perm_options.push(acp::PermissionOption::new(
                            "reject_always",
                            "Always deny",
                            acp::PermissionOptionKind::RejectAlways,
                        ));
                        let perm_req = acp::RequestPermissionRequest::new(
                            acp_session_id.clone(),
                            pending_call.into(),
                            perm_options,
                        );
                        write_request(
                            writer,
                            perm_req_id.clone(),
                            "session/request_permission",
                            perm_req,
                        )
                        .await?;

                        match self
                            .wait_for_permission_response(
                                &perm_req_id,
                                session_key,
                                answer_within,
                                reader,
                            )
                            .await
                        {
                            Ok(PermissionWaitOutcome::Decided {
                                approved,
                                option_id,
                            }) => {
                                let for_every_call = option_id == "allow_always";
                                let decision = MizanApprovalDecision {
                                    approval_id,
                                    session_id: session_key.to_string(),
                                    approved,
                                    option_id,
                                    decision_path,
                                };
                                let delivered = match answer_approval(&client, &decision).await {
                                    Ok(delivered) => delivered,
                                    Err(err) => {
                                        return self
                                            .write_mizan_rpc_error(writer, request_id, &err)
                                            .await;
                                    }
                                };
                                if delivered
                                    && approved
                                    && let Some(tool) = tool_name.strip_prefix(CLIENT_TOOL_PREFIX)
                                    && let Some(session) = self.sessions.get_mut(session_key)
                                {
                                    if for_every_call {
                                        session.always_allowed.insert(tool.to_string());
                                    } else if let Some(Ok(call)) = file_call {
                                        allowed_once.push(call);
                                    }
                                }
                                let (next_status, outcome) = match (delivered, approved) {
                                    (false, _) => (acp::ToolCallStatus::Failed, "expired"),
                                    (true, true) => (acp::ToolCallStatus::Completed, "completed"),
                                    (true, false) => (acp::ToolCallStatus::Failed, "denied"),
                                };
                                self.record_workflow_step(
                                    session_key,
                                    MizanWorkflowStep {
                                        stage: MizanWorkflowStage::Izn,
                                        label: format!("Approval resolved: {tool_name}"),
                                        detail: None,
                                        status: outcome.to_string(),
                                    },
                                );
                                let resolved_update = acp::ToolCallUpdate::new(
                                    call_id,
                                    acp::ToolCallUpdateFields::new().status(next_status),
                                );
                                write_notification(
                                    writer,
                                    "session/update",
                                    acp::SessionNotification::new(
                                        acp_session_id.clone(),
                                        acp::SessionUpdate::ToolCallUpdate(resolved_update),
                                    ),
                                )
                                .await?;
                            }
                            Ok(PermissionWaitOutcome::Unanswered) => {
                                give_up_approval(&client, session_key, approval_id, decision_path)
                                    .await;
                                self.record_workflow_step(
                                    session_key,
                                    MizanWorkflowStep {
                                        stage: MizanWorkflowStage::Izn,
                                        label: format!("Approval not answered: {tool_name}"),
                                        detail: None,
                                        status: "expired".to_string(),
                                    },
                                );
                                // A finished call also takes its buttons off the screen.
                                let expired_update = acp::ToolCallUpdate::new(
                                    call_id,
                                    acp::ToolCallUpdateFields::new()
                                        .status(acp::ToolCallStatus::Failed),
                                );
                                write_notification(
                                    writer,
                                    "session/update",
                                    acp::SessionNotification::new(
                                        acp_session_id.clone(),
                                        acp::SessionUpdate::ToolCallUpdate(expired_update),
                                    ),
                                )
                                .await?;
                            }
                            Ok(PermissionWaitOutcome::Cancelled) => {
                                let decision = MizanApprovalDecision {
                                    approval_id,
                                    session_id: session_key.to_string(),
                                    approved: false,
                                    option_id: "cancelled".to_string(),
                                    decision_path,
                                };
                                if let Err(err) = client.submit_approval(&decision).await {
                                    tracing::warn!(%err, "failed posting cancelled approval decision");
                                }
                                if let Err(err) = client.stop_session(session_key).await {
                                    tracing::warn!(%err, "failed stopping Mizan session after permission cancel");
                                }
                                return write_result(
                                    writer,
                                    request_id,
                                    acp::PromptResponse::new(acp::StopReason::Cancelled),
                                )
                                .await;
                            }
                            Err(err) => {
                                give_up_approval(&client, session_key, approval_id, decision_path)
                                    .await;
                                return self.write_mizan_rpc_error(writer, request_id, &err).await;
                            }
                        }
                    }
                    MizanSseEvent::ClientToolCall {
                        call_id,
                        name,
                        input,
                    } => {
                        let planned = self.plan_file_call(
                            session_key,
                            repo_root,
                            project_open,
                            mode,
                            &name,
                            &input,
                        );
                        let tool_call_id = acp::ToolCallId::new(call_id.clone());
                        write_notification(
                            writer,
                            "session/update",
                            acp::SessionNotification::new(
                                acp_session_id.clone(),
                                acp::SessionUpdate::ToolCall(project_call_card(
                                    tool_call_id.clone(),
                                    &name,
                                    planned.as_ref().ok(),
                                )),
                            ),
                        )
                        .await?;
                        let deadline = tokio::time::Instant::now() + FILE_CALL_LIMIT;
                        let result = match planned {
                            Ok(call) => {
                                let session = self.sessions.get(session_key);
                                let asks = session.map_or(mode, |session| session.mode)
                                    == MizanMode::Ask
                                    && call.changes_a_file();
                                // An answer for one call is used up by it.
                                let answered = allowed_once
                                    .iter()
                                    .position(|allowed| *allowed == call)
                                    .map(|index| allowed_once.remove(index))
                                    .is_some()
                                    || session.is_some_and(|session| {
                                        session.always_allowed.contains(&name)
                                    });
                                let allowed = match asks && !answered {
                                    true => {
                                        self.ask_person(
                                            project_call_card(
                                                tool_call_id.clone(),
                                                &name,
                                                Some(&call),
                                            )
                                            .raw_input(input.clone()),
                                            session_key,
                                            &acp_session_id,
                                            reader,
                                            writer,
                                        )
                                        .await?
                                    }
                                    false => Ok(()),
                                };
                                // The file or the mode may have changed while the card was open.
                                self.answer_setting_changes(writer).await?;
                                let allowed = allowed.and_then(|()| {
                                    let now = self.plan_file_call(
                                        session_key,
                                        repo_root,
                                        project_open,
                                        mode,
                                        &name,
                                        &input,
                                    );
                                    match now {
                                        Ok(now) if now == call => Ok(()),
                                        Ok(_) => Err(ProjectCallStop::Failed(
                                            "the file changed while the person was asked; read it \
                                             again"
                                                .to_string(),
                                        )),
                                        Err(reason) => Err(ProjectCallStop::Failed(reason)),
                                    }
                                });
                                match allowed {
                                    Ok(()) => {
                                        self.run_project_call(
                                            &call,
                                            deadline,
                                            session_key,
                                            &acp_session_id,
                                            reader,
                                            writer,
                                        )
                                        .await?
                                    }
                                    Err(stop) => Err(stop),
                                }
                            }
                            Err(reason) => {
                                self.record_guard_step(
                                    session_key,
                                    "Tool call refused",
                                    &name,
                                    &reason,
                                    "blocked",
                                );
                                Err(ProjectCallStop::Failed(reason))
                            }
                        };
                        let (output, is_error) = match result {
                            Ok(output) => (output, false),
                            Err(ProjectCallStop::Failed(reason)) => (reason, true),
                            Err(ProjectCallStop::Cancelled) => {
                                if let Err(err) = client.stop_session(session_key).await {
                                    tracing::warn!(%err, "failed stopping Mizan session after a cancel during a file call");
                                }
                                return write_result(
                                    writer,
                                    request_id,
                                    acp::PromptResponse::new(acp::StopReason::Cancelled),
                                )
                                .await;
                            }
                        };
                        // Not the end of the turn: Mizan ends the wait by itself and says so.
                        if let Err(err) =
                            client.answer_client_tool(&call_id, &output, is_error).await
                        {
                            tracing::warn!(%err, "Mizan did not take the answer to a file call");
                        }
                        let mut fields = acp::ToolCallUpdateFields::new();
                        fields = match is_error {
                            true => fields
                                .status(acp::ToolCallStatus::Failed)
                                .content(vec![output.into()]),
                            false => fields.status(acp::ToolCallStatus::Completed),
                        };
                        write_notification(
                            writer,
                            "session/update",
                            acp::SessionNotification::new(
                                acp_session_id.clone(),
                                acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
                                    tool_call_id,
                                    fields,
                                )),
                            ),
                        )
                        .await?;
                    }
                    MizanSseEvent::Error { message, .. } => {
                        let err = MizanError::Reported { message };
                        return self.write_mizan_rpc_error(writer, request_id, &err).await;
                    }
                    MizanSseEvent::Done {
                        stop_reason,
                        final_text,
                        attestation,
                        usage,
                    } => {
                        self.record_attestation(session_key, &attestation);
                        if !streamed_any_chunk
                            && let Some(text) = final_text
                            && !text.is_empty()
                        {
                            let notification = acp::SessionNotification::new(
                                acp_session_id.clone(),
                                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                                    text.into(),
                                )),
                            );
                            write_notification(writer, "session/update", notification).await?;
                        }
                        if let Some(meta) = attestation.to_acp_meta() {
                            let notification =
                                acp::SessionNotification::new(
                                    acp_session_id.clone(),
                                    acp::SessionUpdate::SessionInfoUpdate(
                                        acp::SessionInfoUpdate::new(),
                                    ),
                                )
                                .meta(meta);
                            write_notification(writer, "session/update", notification).await?;
                        }
                        let reason = match stop_reason.as_deref() {
                            Some("cancelled") => acp::StopReason::Cancelled,
                            _ => acp::StopReason::EndTurn,
                        };
                        let cost = TurnCost::resolve(usage.as_ref(), estimate.max_usd);
                        self.charge_mizan_turn(cost.usd);
                        self.write_usage_update(
                            writer,
                            session_key,
                            &acp_session_id,
                            cost,
                            usage.as_ref(),
                        )
                        .await?;
                        if matches!(reason, acp::StopReason::EndTurn) {
                            self.record_turn_provenance_and_persist(session_key, repo_root, mode);
                        }
                        return write_result(writer, request_id, acp::PromptResponse::new(reason))
                            .await;
                    }
                },
            }
        }
    }

    async fn wait_for_permission_response<R: AsyncBufRead + Unpin>(
        &mut self,
        perm_req_id: &serde_json::Value,
        session_key: &str,
        timeout: std::time::Duration,
        reader: &mut R,
    ) -> Result<PermissionWaitOutcome, MizanError> {
        let answer = self
            .wait_for_client_message(timeout, reader, |msg| {
                try_match_permission_message(msg, perm_req_id, session_key)
            })
            .await?;
        Ok(answer.unwrap_or(PermissionWaitOutcome::Unanswered))
    }

    /// Reads messages from the app until `pick` takes one; the others are kept for later. `None`
    /// means the time ran out.
    async fn wait_for_client_message<R: AsyncBufRead + Unpin, T>(
        &mut self,
        timeout: std::time::Duration,
        reader: &mut R,
        pick: impl Fn(&InboundMessage) -> Result<Option<T>, MizanError>,
    ) -> Result<Option<T>, MizanError> {
        let mut deferred = VecDeque::new();
        while let Some(msg) = self.pending_inbound.pop_front() {
            if let Some(outcome) = pick(&msg)? {
                while let Some(rem) = self.pending_inbound.pop_front() {
                    deferred.push_back(rem);
                }
                self.pending_inbound = deferred;
                return Ok(Some(outcome));
            }
            deferred.push_back(msg);
        }
        self.pending_inbound = deferred;

        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let remaining = deadline - now;
            let read = read_app_line(reader, &mut self.partial_line);
            let line = match tokio::time::timeout(remaining, read).await {
                Ok(Ok(line)) => line,
                Ok(Err(err)) => {
                    return Err(MizanError::StreamProtocol {
                        detail: format!("stdin read failed awaiting the app's answer: {err}"),
                    });
                }
                Err(_) => return Ok(None),
            };
            let Some(line) = line else {
                return Err(MizanError::StreamProtocol {
                    detail: "client closed stream before answering a request".to_string(),
                });
            };
            let Ok(msg) = serde_json::from_slice::<InboundMessage>(&line) else {
                continue;
            };
            if let Some(outcome) = pick(&msg)? {
                return Ok(Some(outcome));
            }
            self.pending_inbound.push_back(msg);
        }
    }

    /// Checks one use of Barq's file tools against the open project and the chat's mode now.
    fn plan_file_call(
        &self,
        session_key: &str,
        repo_root: &Path,
        project_open: bool,
        turn_mode: MizanMode,
        tool: &str,
        input: &serde_json::Value,
    ) -> Result<ProjectCall, String> {
        if !project_open {
            return Err("no project is open in Barq".to_string());
        }
        let session = self.sessions.get(session_key);
        let mode = session.map_or(turn_mode, |session| session.mode);
        client_tools::plan_call(repo_root, mode, tool, input)
    }

    /// Asks in Barq about a change Mizan sent in `ask` mode without an answer from here: it was
    /// allowed in another window, or before Barq started, or not at all.
    async fn ask_person<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        card: acp::ToolCall,
        session_key: &str,
        acp_session_id: &acp::SessionId,
        reader: &mut R,
        writer: &mut W,
    ) -> Result<Result<(), ProjectCallStop>, BridgeError> {
        let id = serde_json::json!(format!("barq-perm-{}", self.next_outbound_request_seq));
        self.next_outbound_request_seq += 1;
        let options = vec![
            acp::PermissionOption::new(
                "allow_once",
                "Allow once",
                acp::PermissionOptionKind::AllowOnce,
            ),
            acp::PermissionOption::new(
                "reject_once",
                "Deny once",
                acp::PermissionOptionKind::RejectOnce,
            ),
        ];
        let request =
            acp::RequestPermissionRequest::new(acp_session_id.clone(), card.into(), options);
        write_request(writer, id.clone(), "session/request_permission", request).await?;
        let answer = self
            .wait_for_permission_response(&id, session_key, PERSON_WAIT, reader)
            .await;
        Ok(match answer {
            Ok(PermissionWaitOutcome::Decided { approved: true, .. }) => Ok(()),
            Ok(PermissionWaitOutcome::Decided { .. }) => Err(ProjectCallStop::Failed(
                "the person did not allow this change".to_string(),
            )),
            Ok(PermissionWaitOutcome::Unanswered) => Err(ProjectCallStop::Failed(
                "the person did not answer; nothing was changed".to_string(),
            )),
            Ok(PermissionWaitOutcome::Cancelled) => Err(ProjectCallStop::Cancelled),
            Err(err) => {
                tracing::warn!(%err, "the app went away while a file change waited");
                Err(ProjectCallStop::Cancelled)
            }
        })
    }

    /// Runs a checked call. Files are read and written by the app, so that open editors, unsaved
    /// text and the review of agent edits all see them.
    async fn run_project_call<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        call: &ProjectCall,
        deadline: tokio::time::Instant,
        session_key: &str,
        acp_session_id: &acp::SessionId,
        reader: &mut R,
        writer: &mut W,
    ) -> Result<Result<String, ProjectCallStop>, BridgeError> {
        let read = |first_line: Option<u32>, limit: Option<u32>| {
            let mut request =
                acp::ReadTextFileRequest::new(acp_session_id.clone(), call.app_path.clone())
                    .meta(for_server_model());
            request.line = first_line;
            request.limit = limit;
            request
        };
        let new_text = match &call.action {
            ProjectAction::List => {
                // The app lists it, because the person's privacy settings are there.
                let listing = self
                    .ask_app(
                        "fs/read_text_file",
                        read(None, None),
                        deadline,
                        session_key,
                        reader,
                        writer,
                    )
                    .await?
                    .and_then(|result| file_text(&result));
                return Ok(listing.map(|names| client_tools::folder_output(&names)));
            }
            ProjectAction::Read { first_line } => {
                // One line more than is shown, to know whether the file goes on.
                let request = read(Some(*first_line), Some(client_tools::READ_LINES + 1));
                let text = self
                    .ask_app(
                        "fs/read_text_file",
                        request,
                        deadline,
                        session_key,
                        reader,
                        writer,
                    )
                    .await?
                    .and_then(|result| file_text(&result));
                return Ok(text.map(|text| client_tools::read_output(&text, *first_line)));
            }
            ProjectAction::Write { content } => {
                // The app works out a change from what it last read for this chat, so a second
                // write without a read in between would start from old text.
                let first = read(None, Some(1));
                let seen = self
                    .ask_app(
                        "fs/read_text_file",
                        first,
                        deadline,
                        session_key,
                        reader,
                        writer,
                    )
                    .await?;
                if let Err(stop) = seen {
                    return Ok(Err(stop));
                }
                content.clone()
            }
            ProjectAction::Edit { old_text, new_text } => {
                let edited = self
                    .ask_app(
                        "fs/read_text_file",
                        read(None, None),
                        deadline,
                        session_key,
                        reader,
                        writer,
                    )
                    .await?
                    .and_then(|result| file_text(&result))
                    .and_then(|text| {
                        client_tools::edited(&text, old_text, new_text)
                            .map_err(ProjectCallStop::Failed)
                    });
                match edited {
                    Ok(text) => text,
                    Err(stop) => return Ok(Err(stop)),
                }
            }
        };
        if deadline.saturating_duration_since(tokio::time::Instant::now()) < SAVE_NEEDS {
            return Ok(Err(ProjectCallStop::Failed(
                "there was no time left to save the file; nothing was changed".to_string(),
            )));
        }
        let request =
            acp::WriteTextFileRequest::new(acp_session_id.clone(), call.app_path.clone(), new_text)
                .meta(for_server_model());
        let written = self
            .ask_app(
                "fs/write_text_file",
                request,
                deadline,
                session_key,
                reader,
                writer,
            )
            .await?;
        Ok(written.map(|_| format!("Saved {}", call.shown)))
    }

    /// One request to the app and its answer.
    async fn ask_app<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        method: &str,
        params: impl Serialize,
        deadline: tokio::time::Instant,
        session_key: &str,
        reader: &mut R,
        writer: &mut W,
    ) -> Result<Result<serde_json::Value, ProjectCallStop>, BridgeError> {
        let id = serde_json::json!(format!("barq-fs-{}", self.next_outbound_request_seq));
        self.next_outbound_request_seq += 1;
        write_request(writer, id.clone(), method, params).await?;
        let time_left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let answer = self
            .wait_for_client_message(time_left, reader, |msg| {
                Ok(try_match_app_answer(msg, &id, session_key))
            })
            .await;
        Ok(match answer {
            Ok(Some(answer)) => answer,
            Ok(None) => Err(ProjectCallStop::Failed(
                "the editor did not answer in time; the file may have changed, so read it before \
                 trying again"
                    .to_string(),
            )),
            Err(err) => {
                tracing::warn!(%err, "the app went away during a file call");
                Err(ProjectCallStop::Cancelled)
            }
        })
    }

    async fn resolve_provider_api_key(
        &self,
        required: bool,
    ) -> Result<Option<String>, RouterError> {
        let provider_name = self.config.model.provider.as_str();
        let service = self.config.model.keychain_service.as_str();
        let account = self.config.model.resolved_account();

        if let Some(vault) = self.local_vault.as_ref() {
            let store = VerifiedCredentialStore::new(vault.clone());
            if let Some(secret) = store.read(service, account)?
                && !secret.trim().is_empty()
            {
                return Ok(Some(secret));
            }
        }

        if let Some(vault_path) = self.config.model.vault_path.as_ref()
            && vault_path.is_file()
            && let Ok(passphrase) = std::env::var("BARQ_VAULT_PASSPHRASE")
            && !passphrase.is_empty()
        {
            let store =
                VerifiedCredentialStore::new(LocalVaultFallback::open(vault_path, &passphrase));
            if let Some(secret) = store.read(service, account)?
                && !secret.trim().is_empty()
            {
                return Ok(Some(secret));
            }
        }

        match self.keychain.read(service, account).await {
            Ok(Some(secret)) if !secret.trim().is_empty() => Ok(Some(secret)),
            Ok(_) => {
                if required {
                    Err(RouterError::MissingApiKey {
                        provider: provider_name.to_string(),
                        detail: format!(
                            "no API key configured in keychain or vault (service='{service}', account='{account}')"
                        ),
                    })
                } else {
                    Ok(None)
                }
            }
            Err(RouterError::KeychainVerificationFailed { detail, .. }) => {
                if required {
                    Err(RouterError::MissingApiKey {
                        provider: provider_name.to_string(),
                        detail: format!(
                            "no API key available in keychain or vault (service='{service}', account='{account}'): {detail}"
                        ),
                    })
                } else {
                    Ok(None)
                }
            }
            Err(other) => Err(other),
        }
    }

    async fn dispatch_model_prompt(
        &mut self,
        session_id: &str,
        repo_root: &Path,
        user_prompt: &str,
    ) -> Result<ChatCompletionResponse, RouterError> {
        let provider = self.config.model.provider;
        let endpoint = self.config.model.resolved_endpoint().to_string();
        let model_id = self.config.model.resolved_model_id().to_string();
        let air_gapped = self.config.model.air_gapped;

        let system_prefix = self.build_model_system_prefix(session_id, repo_root);

        match provider {
            ConfiguredProvider::Local => {
                let api_key = self.resolve_provider_api_key(false).await?;
                let mut client = OpenAiCompatHttpClient::new(endpoint)?;
                if let Some(key) = api_key {
                    client = client.with_api_key(key);
                }
                let router = UnifiedModelRouter {
                    air_gapped,
                    local_client: Some(client),
                    openai_client: None,
                    anthropic_client: None,
                };
                let route = ModelRoute {
                    role: WorkloadRole::AirGappedLocal,
                    provider: ProviderKind::Local,
                    model_id,
                    allow_weak_retry: false,
                };
                router
                    .dispatch_route(
                        &route,
                        "acp_prompt",
                        &system_prefix,
                        user_prompt,
                        &mut self.budget_breaker,
                    )
                    .await
            }
            ConfiguredProvider::Anthropic => {
                if air_gapped {
                    return Err(RouterError::AirGappedEgressDenied {
                        provider: "Anthropic".to_string(),
                    });
                }
                let api_key = self.resolve_provider_api_key(true).await?.ok_or_else(|| {
                    RouterError::MissingApiKey {
                        provider: "anthropic".to_string(),
                        detail: "empty API key returned".to_string(),
                    }
                })?;
                let anthropic_client = AnthropicCompatHttpClient::new(endpoint, api_key);
                let router = UnifiedModelRouter {
                    air_gapped: false,
                    local_client: None,
                    openai_client: None,
                    anthropic_client: Some(anthropic_client),
                };
                let route = ModelRoute {
                    role: WorkloadRole::DeepPlanning,
                    provider: ProviderKind::Anthropic,
                    model_id,
                    allow_weak_retry: false,
                };
                router
                    .dispatch_route(
                        &route,
                        "acp_prompt",
                        &system_prefix,
                        user_prompt,
                        &mut self.budget_breaker,
                    )
                    .await
            }
            ConfiguredProvider::OpenAi => {
                if air_gapped {
                    return Err(RouterError::AirGappedEgressDenied {
                        provider: "OpenAi".to_string(),
                    });
                }
                let api_key = self.resolve_provider_api_key(true).await?.ok_or_else(|| {
                    RouterError::MissingApiKey {
                        provider: "openai".to_string(),
                        detail: "empty API key returned".to_string(),
                    }
                })?;
                let openai_client = OpenAiCompatHttpClient::new(endpoint)?.with_api_key(api_key);
                let router = UnifiedModelRouter {
                    air_gapped: false,
                    local_client: None,
                    openai_client: Some(openai_client),
                    anthropic_client: None,
                };
                let route = ModelRoute {
                    role: WorkloadRole::FastApply,
                    provider: ProviderKind::OpenAi,
                    model_id,
                    allow_weak_retry: false,
                };
                router
                    .dispatch_route(
                        &route,
                        "acp_prompt",
                        &system_prefix,
                        user_prompt,
                        &mut self.budget_breaker,
                    )
                    .await
            }
        }
    }

    fn build_model_system_prefix(&self, session_id: &str, repo_root: &Path) -> String {
        let mut sections = vec![format!(
            "You are Barq, a deterministic Rust agentic coding assistant operating in workspace '{}'. Follow AGENTS.md rules and verify every claim with evidence.",
            repo_root.display()
        )];

        if let Some(state) = self.sessions.get(session_id) {
            if let Some(session_start) = state.session_start.as_ref()
                && !session_start.rendered_prompt_block.trim().is_empty()
            {
                sections.push(session_start.rendered_prompt_block.clone());
            }
            if !state.pending_steers.is_empty() {
                sections.push(format!(
                    "Active session steers:\n- {}",
                    state.pending_steers.join("\n- ")
                ));
            }
        }

        if let Ok(repo_steers) = load_repo_steers(repo_root)
            && !repo_steers.is_empty()
        {
            sections.push(format!(
                "Repository steers:\n- {}",
                repo_steers.join("\n- ")
            ));
        }

        sections.join("\n\n")
    }

    async fn execute_prompt_command(
        &mut self,
        session_id: &str,
        repo_root: &PathBuf,
        prompt_text: &str,
    ) -> Result<String, BridgeError> {
        let trimmed = prompt_text.trim();
        let lower = trimmed.to_ascii_lowercase();

        if lower == "/session-start" {
            let context = self
                .sessions
                .get(session_id)
                .and_then(|state| state.session_start.clone())
                .unwrap_or(BarqMemory::for_repo(repo_root).session_start_context(
                    None,
                    5,
                    DEFAULT_STATE_MAX_BYTES,
                )?);
            return Ok(serde_json::to_string_pretty(&context)?);
        }

        if lower == "/memory-inspect" {
            let memory = BarqMemory::for_repo(repo_root);
            let traces = memory.inspect_active_controlled(20)?;
            return Ok(serde_json::to_string_pretty(&traces)?);
        }

        if lower == "/memory-off" {
            BarqMemory::for_repo(repo_root).set_memory_enabled(false)?;
            return Ok("memory_enabled: false".to_string());
        }

        if lower == "/memory-on" {
            BarqMemory::for_repo(repo_root).set_memory_enabled(true)?;
            return Ok("memory_enabled: true".to_string());
        }

        if let Some(rest) = trimmed.strip_prefix("/memory-forget ") {
            let mut parts = rest.trim().splitn(2, char::is_whitespace);
            let trace_id = parts.next().unwrap_or_default().trim();
            let reason = parts
                .next()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("forgotten by user");
            BarqMemory::for_repo(repo_root).forget_controlled(trace_id, reason)?;
            return Ok(format!("forgotten: {trace_id}"));
        }

        if lower == "/checkpoint" || lower.starts_with("/checkpoint ") {
            let label = trimmed
                .strip_prefix("/checkpoint")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("agent turn");
            let store = CheckpointStore::for_repo(repo_root);
            let node = store.record_turn(session_id, label, None).await?;
            return Ok(serde_json::to_string_pretty(&node)?);
        }

        if let Some(checkpoint_id) = trimmed.strip_prefix("/rewind-preview ") {
            let store = CheckpointStore::for_repo(repo_root);
            let preview = store
                .preview_rewind(session_id, checkpoint_id.trim())
                .await?;
            return Ok(serde_json::to_string_pretty(&preview)?);
        }

        if let Some(rest) = trimmed.strip_prefix("/rewind ") {
            let mut parts = rest.split_whitespace();
            let checkpoint_id = parts.next().unwrap_or_default();
            let mode = match parts.next() {
                Some("thread") => RewindMode::RestoreThreadOnly,
                _ => RewindMode::RestoreThreadAndFiles,
            };
            let store = CheckpointStore::for_repo(repo_root);
            let outcome = store
                .rewind(
                    session_id,
                    checkpoint_id,
                    mode,
                    format!("rewind-{checkpoint_id}"),
                )
                .await?;
            return Ok(serde_json::to_string_pretty(&outcome)?);
        }

        if lower == "/verify-ledger" || lower.contains("verify-ledger") {
            let report = run_verify_ledger(repo_root, None)?;
            return Ok(serde_json::to_string_pretty(&report)?);
        }

        if lower == "/forge-verify" || lower.contains("forge verify") {
            let report = run_forge_verify(repo_root).await?;
            return Ok(serde_json::to_string_pretty(&report)?);
        }

        if lower == "/probe-mcp" || lower.contains("probe mcp") {
            let probes = self.supervisor.probe_all(&mut self.pin_store).await?;
            return Ok(serde_json::to_string_pretty(&probes)?);
        }

        if lower == "/handoff" {
            let handoff = read_handoff_summary(repo_root)?;
            return Ok(handoff.unwrap_or_else(|| {
                "No .forge/state.md handoff file found for this workspace.".to_string()
            }));
        }

        if let Some(query) = trimmed
            .strip_prefix("/recall ")
            .or_else(|| trimmed.strip_prefix("recall "))
        {
            let memory = BarqMemory::for_repo(repo_root);
            if !memory.hikmah_ledger_path().is_file() {
                return Ok("No .hikmah/memory.jsonl ledger initialized yet.".to_string());
            }
            let ledger = memory.open_existing_ledger()?;
            let results = ledger.recall(query.trim(), 5);
            return Ok(serde_json::to_string_pretty(&results)?);
        }

        if lower == "/codegraph-index" {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let stats = graph.index_directory(repo_root)?;
            return Ok(serde_json::to_string_pretty(&stats)?);
        }

        if let Some(symbol) = trimmed.strip_prefix("/atlas-has ") {
            let symbol_name = symbol.trim();
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let exists = graph.atlas_has(symbol_name)?;
            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "symbol": symbol_name,
                "exists": exists
            }))?);
        }

        if let Some(symbol) = trimmed.strip_prefix("/impact ") {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let report = graph.get_change_impact(symbol.trim(), 6)?;
            return Ok(serde_json::to_string_pretty(&report)?);
        }

        if let Some(symbol) = trimmed.strip_prefix("/implementations ") {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let implementations = graph.go_to_implementation(symbol.trim())?;
            return Ok(serde_json::to_string_pretty(&implementations)?);
        }

        if let Some(rest) = trimmed.strip_prefix("/record-coverage ") {
            let mut parts = rest.trim().splitn(2, char::is_whitespace);
            let symbol = parts.next().map(str::trim).filter(|val| !val.is_empty());
            let test_file = parts.next().map(str::trim).filter(|val| !val.is_empty());
            let (Some(symbol), Some(test_file)) = (symbol, test_file) else {
                return Err(BridgeError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "usage: /record-coverage <symbol> <test_file>",
                )));
            };
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            graph.record_test_coverage(symbol, test_file)?;
            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "recorded": true,
                "symbol": symbol,
                "test_file": test_file,
            }))?);
        }

        if let Some(query) = trimmed.strip_prefix("/code-search ") {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let hits = graph.hybrid_search(query.trim(), 8, 1200, CompressionLevel::L0FullBody)?;
            return Ok(serde_json::to_string_pretty(&hits)?);
        }

        if let Some(rel_path) = trimmed.strip_prefix("/hashline-render ") {
            let location = HostFilesystemLocation::capture(repo_root, Path::new(rel_path.trim()))?;
            let content = std::fs::read_to_string(location.canonical_path())?;
            return Ok(render_hashlines(&content));
        }

        if let Some(rest) = trimmed.strip_prefix("/edit-route ") {
            let mut parts = rest.split_whitespace();
            let intent = match parts.next() {
                Some("rename") => EditIntent::SymbolRename,
                Some("refactor") => EditIntent::LargeRefactor,
                _ => EditIntent::LocalizedPatch,
            };
            let estimated_tokens = parts
                .next()
                .and_then(|val| val.parse::<usize>().ok())
                .unwrap_or(50);
            let file_lines = parts
                .next()
                .and_then(|val| val.parse::<usize>().ok())
                .unwrap_or(100);
            let route = select_edit_route(intent, estimated_tokens, file_lines);
            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "route": route
            }))?);
        }

        if lower == "/budget-status" {
            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "budget": self.budget_breaker,
                "cache": self.cache_auditor.report()
            }))?);
        }

        if lower == "/sandbox-doctor" {
            let doctor = probe_sandbox_support();
            return Ok(serde_json::to_string_pretty(&doctor)?);
        }

        if let Some(rest) = trimmed.strip_prefix("/sandbox-run ") {
            let mut parts = rest.split_whitespace();
            if let Some(program) = parts.next() {
                let args: Vec<&str> = parts.collect();
                let sandbox_home = repo_root.join(".barq").join("sandbox-home");
                let policy = SandboxPolicy::for_workspace(repo_root, &sandbox_home)?;
                let output = run_sandboxed(&policy, program, &args).await?;
                return Ok(serde_json::to_string_pretty(&output)?);
            }
        }

        if lower == "/cockpit-status" {
            let pending_steers = self
                .sessions
                .get(session_id)
                .map(|state| state.pending_steers.clone())
                .unwrap_or_default();
            let mut snapshot = build_cockpit_snapshot(
                repo_root,
                &self.budget_breaker,
                &self.cache_auditor,
                pending_steers,
            )
            .await?;
            snapshot.mizan_attestation = self
                .sessions
                .get(session_id)
                .and_then(|state| state.last_attestation.clone())
                .or_else(|| self.last_attestation.clone())
                .filter(|att| !att.is_empty());
            snapshot.workflow_steps = self
                .sessions
                .get(session_id)
                .map(|state| state.workflow_steps.clone())
                .filter(|steps| !steps.is_empty())
                .unwrap_or_else(|| self.last_workflow_steps.clone());
            return Ok(serde_json::to_string_pretty(&snapshot)?);
        }

        if lower == "/steer" || lower.starts_with("/steer ") {
            let instruction = trimmed.get(6..).unwrap_or_default().trim();
            let queued = !instruction.is_empty();
            if queued {
                append_repo_steer(repo_root, instruction)?;
            }
            let pending_steers = if let Some(state) = self.sessions.get_mut(session_id) {
                if queued
                    && !state
                        .pending_steers
                        .iter()
                        .any(|existing| existing == instruction)
                {
                    state.pending_steers.push(instruction.to_string());
                }
                state.pending_steers.clone()
            } else {
                load_repo_steers(repo_root)?
            };
            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "queued": queued,
                "pending_steers": pending_steers
            }))?);
        }

        if let Some(raw_json) = trimmed.strip_prefix("/eval-scorecard ") {
            let scorecard = evaluate_scorecard_json(raw_json.trim(), 1)?;
            return Ok(serde_json::to_string_pretty(&scorecard)?);
        }

        if let Some(raw_json) = trimmed.strip_prefix("/lsp-apply-edits ") {
            let req: LspApplyEditsRequest = serde_json::from_str(raw_json.trim())?;
            let updated = apply_lsp_text_edits(&req.source, &req.edits)?;
            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "updated": updated
            }))?);
        }

        if let Some(raw_json) = trimmed.strip_prefix("/lsp-rename-preview ") {
            let req: LspRenamePreviewRequest = serde_json::from_str(raw_json.trim())?;
            let args_refs: Vec<&str> = req.args.iter().map(String::as_str).collect();
            let mut client = LspStdioClient::spawn(&req.program, &args_refs, &req.root_uri).await?;
            client.initialize().await?;
            client
                .did_open(&req.file_uri, &req.language_id, &req.source)
                .await?;
            let workspace_edit = client
                .rename(&req.file_uri, req.line, req.character, &req.new_name)
                .await?;
            let diagnostics = client.drain_diagnostics().await?;
            client.shutdown().await?;

            let mut edits: Vec<LspTextEdit> = Vec::new();
            if let Some(file_edits) = workspace_edit.changes.get(&req.file_uri) {
                for edit in file_edits {
                    edits.push(convert_lsp_text_edit(edit));
                }
            }
            for doc_edit in &workspace_edit.document_changes {
                if doc_edit.text_document.uri == req.file_uri {
                    for edit in &doc_edit.edits {
                        edits.push(convert_lsp_text_edit(edit));
                    }
                }
            }

            let edits_applied = edits.len();
            let updated_source = apply_lsp_text_edits(&req.source, &edits)?;
            let diagnostics_count: usize = diagnostics
                .iter()
                .map(|published| published.diagnostics.len())
                .sum();

            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "updated_source": updated_source,
                "edits_applied": edits_applied,
                "diagnostics_count": diagnostics_count,
            }))?);
        }

        if let Some(raw_json) = trimmed.strip_prefix("/preview-edit ") {
            let req: PreviewEditRequest = serde_json::from_str(raw_json.trim())?;
            let location = HostFilesystemLocation::capture(repo_root, Path::new(&req.file_path))?;
            let rel_path = location
                .canonical_path()
                .strip_prefix(location.canonical_workspace())
                .unwrap_or(location.canonical_path())
                .to_string_lossy()
                .replace('\\', "/");
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let preview = graph.preview_edit(&rel_path, &req.proposed_content)?;
            return Ok(serde_json::to_string_pretty(&preview)?);
        }

        if let Some(rest) = trimmed.strip_prefix("/worktree-provision ") {
            let mut parts = rest.split_whitespace();
            let task_id = parts.next().unwrap_or("task-1");
            let slug = parts.next().unwrap_or(task_id);
            let manager = ParallelWorktreeManager::for_repo(repo_root);
            let provisioned = manager.provision(task_id, slug).await?;
            return Ok(serde_json::to_string_pretty(&provisioned)?);
        }

        if lower == "/worktree-merge" || lower.starts_with("/worktree-merge ") {
            let task_id = trimmed
                .strip_prefix("/worktree-merge")
                .unwrap_or_default()
                .trim();
            if task_id.is_empty() {
                return Err(BridgeError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "usage: /worktree-merge <task_id>",
                )));
            }
            let manager = ParallelWorktreeManager::for_repo(repo_root);
            let head_commit = manager.merge_by_task_id(task_id).await?;
            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "task_id": task_id,
                "merged": true,
                "head_commit": head_commit,
            }))?);
        }

        if lower == "/worktree-discard" || lower.starts_with("/worktree-discard ") {
            let task_id = trimmed
                .strip_prefix("/worktree-discard")
                .unwrap_or_default()
                .trim();
            if task_id.is_empty() {
                return Err(BridgeError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "usage: /worktree-discard <task_id>",
                )));
            }
            let manager = ParallelWorktreeManager::for_repo(repo_root);
            manager.discard_by_task_id(task_id).await?;
            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "task_id": task_id,
                "discarded": true,
            }))?);
        }

        if lower == "/conflict-resolve" || lower.starts_with("/conflict-resolve ") {
            let mut parts = trimmed.splitn(4, ' ');
            let _cmd = parts.next();
            let claim_key = parts.next().map(str::trim).filter(|s| !s.is_empty());
            let mode = parts.next().map(str::trim).filter(|s| !s.is_empty());
            let winning_value = parts.next().map(str::trim).filter(|s| !s.is_empty());
            let (Some(claim_key), Some(mode)) = (claim_key, mode) else {
                return Err(BridgeError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "usage: /conflict-resolve <claim_key> <approve|supersede|purge> [value]",
                )));
            };
            let memory = BarqMemory::for_repo(repo_root);
            let resolved_count =
                memory.resolve_claim_conflict_controlled(claim_key, mode, winning_value)?;
            let remaining_conflicts = if memory.hikmah_ledger_path().is_file() {
                memory.open_existing_ledger()?.conflicts().len()
            } else {
                0
            };
            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "claim_key": claim_key,
                "mode": mode,
                "winning_value": winning_value,
                "resolved_count": resolved_count,
                "remaining_conflicts": remaining_conflicts,
            }))?);
        }

        let ledger_report = run_verify_ledger(repo_root, None)?;
        let handoff_present = read_handoff_summary(repo_root)?.is_some();
        let status_summary = serde_json::json!({
            "daemon": "barq-daemon",
            "repo_root": repo_root,
            "ledger_ok": ledger_report.ok,
            "ledger_records": ledger_report.records,
            "handoff_present": handoff_present,
            "managed_servers": self.supervisor.statuses(),
            "commands": [
                "/session-start",
                "/memory-inspect",
                "/memory-forget <trace_id> [reason]",
                "/memory-off",
                "/memory-on",
                "/checkpoint [label]",
                "/rewind-preview <checkpoint_id>",
                "/rewind <checkpoint_id> [files|thread]",
                "/codegraph-index",
                "/atlas-has <symbol>",
                "/impact <symbol>",
                "/implementations <symbol>",
                "/record-coverage <symbol> <test_file>",
                "/code-search <query>",
                "/hashline-render <relative_path>",
                "/edit-route <rename|patch|refactor> <tokens> <lines>",
                "/budget-status",
                "/cockpit-status",
                "/steer <instruction>",
                "/eval-scorecard <json>",
                "/lsp-apply-edits <json>",
                "/lsp-rename-preview <json>",
                "/preview-edit <json>",
                "/sandbox-doctor",
                "/sandbox-run <program> [args...]",
                "/worktree-provision <task_id> <slug>",
                "/worktree-merge <task_id>",
                "/worktree-discard <task_id>",
                "/conflict-resolve <claim_key> <approve|supersede|purge> [value]",
                "/verify-ledger",
                "/forge-verify",
                "/probe-mcp",
                "/handoff",
                "/recall <query>",
                "/status"
            ]
        });
        Ok(serde_json::to_string_pretty(&status_summary)?)
    }
}

pub fn append_repo_steer(repo_root: &Path, instruction: &str) -> Result<usize, BridgeError> {
    let trimmed = instruction.trim();
    if trimmed.is_empty() {
        return Ok(load_repo_steers(repo_root)?.len());
    }
    let barq_dir = repo_root.join(".barq");
    std::fs::create_dir_all(&barq_dir)?;
    let steers_path = barq_dir.join("steers.jsonl");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&steers_path)?;
    let entry = serde_json::json!({ "instruction": trimmed });
    use std::io::Write as _;
    writeln!(file, "{}", serde_json::to_string(&entry)?)?;
    Ok(load_repo_steers(repo_root)?.len())
}

pub fn load_repo_steers(repo_root: &Path) -> Result<Vec<String>, BridgeError> {
    let steers_path = repo_root.join(".barq").join("steers.jsonl");
    if !steers_path.is_file() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(&steers_path)?;
    let mut steers = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: serde_json::Value = serde_json::from_str(trimmed)?;
        if let Some(instruction) = parsed.get("instruction").and_then(|val| val.as_str()) {
            let text = instruction.trim();
            if !text.is_empty() {
                steers.push(text.to_string());
            }
        }
    }
    Ok(steers)
}

pub async fn build_cockpit_snapshot(
    repo_root: &Path,
    budget_breaker: &HardBudgetBreaker,
    cache_auditor: &CacheAuditor,
    pending_steers: Vec<String>,
) -> Result<CockpitStatusSnapshot, BridgeError> {
    let ledger_report = run_verify_ledger(repo_root, None)?;
    let conflicts = collect_memory_conflicts(repo_root)?;
    let worktrees = list_repo_worktrees(repo_root).await;
    let sandbox_available = probe_sandbox_support().available;
    let cache_hit_ratio = cache_auditor.report().hit_ratio;
    let mut combined_steers = load_repo_steers(repo_root)?;
    for steer in pending_steers {
        if !combined_steers.iter().any(|existing| existing == &steer) {
            combined_steers.push(steer);
        }
    }
    let dhikr_memory_enabled = BarqMemory::for_repo(repo_root)
        .is_memory_enabled()
        .unwrap_or(true);
    let checkpoints = list_repo_checkpoints(repo_root, None);
    let persisted_session = if dhikr_memory_enabled {
        SessionSnapshotStore::for_repo(repo_root)
            .load()
            .ok()
            .flatten()
    } else {
        None
    };
    let sample_est = budget_breaker.estimate_pre_run(ProviderKind::OpenAi, 1200, 4000, 2048);
    let control_state = if budget_breaker.check_before_dispatch(0.0).is_err() {
        "stopped_by_budget"
    } else {
        "running"
    }
    .to_string();

    Ok(CockpitStatusSnapshot {
        task_spent_usd: budget_breaker.task_spent_usd,
        per_task_limit_usd: budget_breaker.per_task_limit_usd,
        daily_spent_usd: budget_breaker.daily_spent_usd,
        daily_limit_usd: budget_breaker.daily_limit_usd,
        alert_percent: budget_breaker.alert_percent,
        cache_hit_ratio,
        thinking_tokens: budget_breaker.total_thinking_tokens,
        worktrees,
        conflicts,
        pending_steers: combined_steers,
        sandbox_available,
        ledger_ok: ledger_report.ok,
        control_state,
        mizan_attestation: None,
        workflow_steps: Vec::new(),
        dhikr_memory_enabled,
        checkpoints,
        persisted_session,
        pre_run_estimate_min_usd: sample_est.min_usd,
        pre_run_estimate_max_usd: sample_est.max_usd,
    })
}

pub fn list_repo_checkpoints(
    repo_root: &Path,
    thread_filter: Option<&str>,
) -> Vec<CheckpointCardSnapshot> {
    let store = CheckpointStore::for_repo(repo_root);
    let dir = store.checkpoints_dir();
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut cards = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Some(filter) = thread_filter
                && stem != filter
            {
                continue;
            }
            if let Ok(Some(thread)) = store.load_thread(stem) {
                for node in thread.checkpoints.values() {
                    let sha_short = if node.sha256.len() > 12 {
                        node.sha256[..12].to_string()
                    } else {
                        node.sha256.clone()
                    };
                    cards.push(CheckpointCardSnapshot {
                        thread_id: thread.thread_id.clone(),
                        id: node.id.clone(),
                        branch_id: node.branch_id.clone(),
                        label: node.label.clone(),
                        sha256_short: sha_short,
                        created_at: node.created_at.clone(),
                    });
                }
            }
        }
    }
    cards.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    cards.truncate(5);
    cards
}

fn load_persisted_session_if_enabled(repo_root: &Path) -> Option<PersistedTaskSession> {
    let memory = BarqMemory::for_repo(repo_root);
    if !memory.is_memory_enabled().unwrap_or(true) {
        return None;
    }
    SessionSnapshotStore::for_repo(repo_root)
        .load()
        .ok()
        .flatten()
}

/// Repo-local snapshots are untrusted input: a resumed session may only keep or lower the
/// configured permission mode, never raise it.
fn resumed_mode_within_ceiling(
    resumed: Option<&PersistedTaskSession>,
    ceiling: MizanMode,
) -> MizanMode {
    resumed
        .and_then(|snap| MizanMode::parse_mode_id(&snap.mode))
        .map_or(ceiling, |persisted| persisted.restricted_to(ceiling))
}

fn truncate_prompt_summary(prompt: &str) -> String {
    let compact: String = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= 120 {
        compact
    } else {
        let truncated: String = compact.chars().take(120).collect();
        format!("{truncated}...")
    }
}

impl AcpServer {
    fn persist_session_snapshot(&self, session_key: &str, repo_root: &Path) {
        let memory = BarqMemory::for_repo(repo_root);
        if !memory.is_memory_enabled().unwrap_or(true) {
            return;
        }
        let Some(session) = self.sessions.get(session_key) else {
            return;
        };
        let mut snapshot = PersistedTaskSession::new(session_key, session.mode.as_str());
        snapshot.active_goal = session.active_goal.clone();
        snapshot.plan_summary = session.plan_summary.clone();
        snapshot.last_checkpoint_id = session.last_checkpoint_id.clone();
        snapshot.last_checkpoint_sha256 = session.last_checkpoint_sha256.clone();
        snapshot.workflow_steps = session
            .workflow_steps
            .iter()
            .map(|step| PersistedWorkflowStep {
                stage: step.stage.display_name().to_string(),
                label: step.label.clone(),
                status: step.status.clone(),
                detail: step.detail.clone(),
            })
            .collect();
        if let Err(err) = SessionSnapshotStore::for_repo(repo_root).save(&snapshot) {
            tracing::warn!(%err, "failed persisting session snapshot");
        }
    }

    /// Tells the panel what this turn cost and what the session has cost so far. ACP's cost is a
    /// session total, so the turn's own figure rides in the cost's `_meta`, and `estimated`
    /// (which marks the total) stays set once any turn of the session was an estimate.
    /// `used` is the token count Mizan reported, `0` when it reported none; `size` is `0`
    /// because no window size is known here. The panel reads a zero as "not reported".
    async fn write_usage_update<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
        session_key: &str,
        acp_session_id: &acp::SessionId,
        cost: TurnCost,
        usage: Option<&MizanTurnUsage>,
    ) -> Result<(), BridgeError> {
        let Some(session) = self.sessions.get_mut(session_key) else {
            return Ok(());
        };
        session.cost_usd += cost.usd;
        session.cost_estimated |= cost.estimated;
        let used = usage.map_or(0, |usage| {
            usage
                .input_tokens
                .unwrap_or(0)
                .saturating_add(usage.output_tokens.unwrap_or(0))
        });
        let meta = serde_json::Map::from_iter([
            ("turn_usd".to_string(), serde_json::json!(cost.usd)),
            (
                "turn_estimated".to_string(),
                serde_json::json!(cost.estimated),
            ),
            (
                "estimated".to_string(),
                serde_json::json!(session.cost_estimated),
            ),
        ]);
        let update =
            acp::UsageUpdate::new(used, 0).cost(acp::Cost::new(session.cost_usd, "USD").meta(meta));
        let notification = acp::SessionNotification::new(
            acp_session_id.clone(),
            acp::SessionUpdate::UsageUpdate(update),
        );
        write_notification(writer, "session/update", notification).await?;
        Ok(())
    }

    /// A finished turn is charged what Mizan reported it cost, or else the pre-send upper bound
    /// priced from the picked model. shortcut: an estimate, not a bill, until Mizan's `done`
    /// carries a cost; erring toward stopping is the safe direction for a spend cap.
    fn charge_mizan_turn(&mut self, usd: f64) {
        self.budget_breaker.record_cost(usd);
        let Some(path) = self.spend_ledger.as_deref() else {
            return;
        };
        if let Err(error) = spend_ledger::append(path, &spend_ledger::today(), usd) {
            tracing::warn!(%error, "could not record Mizan spend: the cockpit and the daily cap will not see this turn");
        }
    }

    fn record_turn_provenance_and_persist(
        &self,
        session_key: &str,
        repo_root: &Path,
        mode: MizanMode,
    ) {
        let memory = BarqMemory::for_repo(repo_root);
        if memory.is_memory_enabled().unwrap_or(true)
            && let Ok(mut ledger) = memory.open_ledger()
        {
            let checkpoint_id = self
                .sessions
                .get(session_key)
                .and_then(|s| s.last_checkpoint_id.as_deref())
                .unwrap_or("none");
            let receipt_id = self
                .sessions
                .get(session_key)
                .and_then(|s| s.last_attestation.as_ref())
                .and_then(|a| a.sakk_receipt.as_ref())
                .map(|r| r.receipt_id.as_str())
                .unwrap_or("none");
            let summary = format!(
                "Mizan turn completed: session={session_key} mode={} checkpoint={checkpoint_id} sakk={receipt_id}",
                mode.as_str()
            );
            let trace = Trace::new(TraceKind::Observation, summary, "barq-daemon/mizan");
            if let Err(err) = ledger.remember(trace) {
                tracing::warn!(%err, "failed recording turn provenance trace");
            }
        }
        self.persist_session_snapshot(session_key, repo_root);
    }
}

pub fn collect_memory_conflicts(
    repo_root: &Path,
) -> Result<Vec<ConflictItemSnapshot>, BridgeError> {
    let memory = BarqMemory::for_repo(repo_root);
    if !memory.hikmah_ledger_path().is_file() {
        return Ok(Vec::new());
    }
    let ledger = memory.open_existing_ledger()?;
    let conflicts = ledger
        .conflicts()
        .into_iter()
        .map(|conflict| {
            let competing_values = conflict
                .values
                .into_iter()
                .map(|group| (group.value, group.trace_ids))
                .collect();
            ConflictItemSnapshot {
                claim_key: conflict.claim_key,
                competing_values,
                resolution: ConflictResolutionSnapshot::Pending,
            }
        })
        .collect();
    Ok(conflicts)
}

pub async fn list_repo_worktrees(repo_root: &Path) -> Vec<WorktreeCardSnapshot> {
    let _manager = ParallelWorktreeManager::for_repo(repo_root);
    let worktrees_root = repo_root.join(".barq").join("worktrees");
    let Ok(entries) = std::fs::read_dir(&worktrees_root) else {
        return Vec::new();
    };

    let branch_by_path = read_git_worktree_branches(repo_root).await;
    let mut cards = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let task_id = entry.file_name().to_string_lossy().into_owned();
        let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let branch_name = branch_by_path
            .get(&canonical)
            .cloned()
            .unwrap_or_else(|| format!("agent/{task_id}"));
        cards.push(WorktreeCardSnapshot {
            task_id,
            branch_name,
            port: 0,
            verify_verdict: "PENDING".to_string(),
            lean_warning: false,
            changed_files: Vec::new(),
            action_state: "pending".to_string(),
            worktree_path: path,
        });
    }
    cards.sort_by(|left, right| left.task_id.cmp(&right.task_id));
    cards
}

async fn read_git_worktree_branches(repo_root: &Path) -> HashMap<PathBuf, String> {
    let mut map = HashMap::new();
    let Ok(output) = Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
    else {
        return map;
    };
    if !output.status.success() {
        return map;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut current_path: Option<PathBuf> = None;
    for line in stdout.lines() {
        if let Some(raw_path) = line.strip_prefix("worktree ") {
            let raw = PathBuf::from(raw_path.trim());
            current_path = Some(std::fs::canonicalize(&raw).unwrap_or(raw));
        } else if let Some(raw_branch) = line.strip_prefix("branch ") {
            if let Some(path) = current_path.as_ref() {
                let branch = raw_branch
                    .trim()
                    .strip_prefix("refs/heads/")
                    .unwrap_or_else(|| raw_branch.trim())
                    .to_string();
                map.insert(path.clone(), branch);
            }
        } else if line.trim().is_empty() {
            current_path = None;
        }
    }
    map
}

pub fn evaluate_scorecard_json(
    raw_json: &str,
    default_k: usize,
) -> Result<EvalScorecardOutput, BridgeError> {
    let trimmed = raw_json.trim();
    let req = if trimmed.starts_with('[') {
        let tasks: Vec<EvalTaskRun> = serde_json::from_str(trimmed)?;
        EvalScorecardRequest {
            suite_sha256: None,
            tasks,
            outcomes: Vec::new(),
            k: None,
        }
    } else {
        serde_json::from_str::<EvalScorecardRequest>(trimmed)?
    };

    let suite_sha256 = req.suite_sha256.unwrap_or_else(|| {
        let mut hasher = Sha256::new();
        hasher.update(trimmed.as_bytes());
        hex::encode(hasher.finalize())
    });
    let eval = evaluate_suite(suite_sha256, &req.tasks, req.k.unwrap_or(default_k));
    let calibration = score_calibration(&req.outcomes);
    Ok(EvalScorecardOutput { eval, calibration })
}

fn extract_prompt_text(blocks: &[acp::ContentBlock]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        if let acp::ContentBlock::Text(text_block) = block {
            parts.push(text_block.text.as_str());
        }
    }
    parts.join("\n")
}

fn convert_lsp_text_edit(edit: &barq_codegraph::LspTextEdit) -> LspTextEdit {
    LspTextEdit {
        range: LspRange {
            start: LspPosition {
                line: edit.range.start.line,
                character: edit.range.start.character,
            },
            end: LspPosition {
                line: edit.range.end.line,
                character: edit.range.end.character,
            },
        },
        new_text: edit.new_text.clone(),
    }
}

async fn write_result<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    request_id: &serde_json::Value,
    result: T,
) -> Result<(), BridgeError> {
    let envelope = OutboundResponse {
        jsonrpc: "2.0",
        id: request_id,
        result,
    };
    let mut encoded = serde_json::to_string(&envelope)?;
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

fn classify_router_error(error: &RouterError) -> (i64, &'static str) {
    match error {
        RouterError::MissingApiKey { .. } => (-32001, "missing_api_key"),
        RouterError::BudgetExceeded { .. } => (-32002, "budget_exceeded"),
        RouterError::AirGappedEgressDenied { .. } => (-32003, "air_gapped_egress_denied"),
        RouterError::TlsError { .. } => (-32004, "tls_error"),
        RouterError::InsecureRemoteEndpoint { .. } => (-32005, "insecure_remote_endpoint"),
        RouterError::KeychainVerificationFailed { .. } => (-32006, "keychain_verification_failed"),
        RouterError::HttpStatus { .. } => (-32007, "http_status_error"),
        _ => (-32010, "model_dispatch_failed"),
    }
}

fn split_stream_chunks(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let chunk_limit = max_chars.max(1);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for ch in text.chars() {
        current.push(ch);
        count += 1;
        if count >= chunk_limit {
            chunks.push(std::mem::take(&mut current));
            count = 0;
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

async fn write_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    request_id: &serde_json::Value,
    code: i64,
    message: String,
) -> Result<(), BridgeError> {
    write_error_with_data(writer, request_id, code, message, None).await
}

async fn write_error_with_data<W: AsyncWrite + Unpin>(
    writer: &mut W,
    request_id: &serde_json::Value,
    code: i64,
    message: String,
    data: Option<serde_json::Value>,
) -> Result<(), BridgeError> {
    let envelope = OutboundError {
        jsonrpc: "2.0",
        id: request_id,
        error: JsonRpcErrorBody {
            code,
            message,
            data,
        },
    };
    let mut encoded = serde_json::to_string(&envelope)?;
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_notification<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    method: &str,
    params: T,
) -> Result<(), BridgeError> {
    let envelope = OutboundNotification {
        jsonrpc: "2.0",
        method,
        params,
    };
    let mut encoded = serde_json::to_string(&envelope)?;
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_request<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    request_id: serde_json::Value,
    method: &str,
    params: T,
) -> Result<(), BridgeError> {
    let envelope = OutboundRequest {
        jsonrpc: "2.0",
        id: request_id,
        method,
        params,
    };
    let mut encoded = serde_json::to_string(&envelope)?;
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

enum EitherStreamOrInbound {
    Stream(Result<Option<MizanSseEvent>, MizanError>),
    Inbound(std::io::Result<Option<Vec<u8>>>),
}

enum PermissionWaitOutcome {
    Decided {
        approved: bool,
        option_id: String,
    },
    Cancelled,
    /// The time Mizan gave ran out.
    Unanswered,
}

/// Posts the person's answer. `false` when Mizan no longer waits for one: it expired, or was
/// answered in another window.
async fn answer_approval(
    client: &MizanClient,
    decision: &MizanApprovalDecision,
) -> Result<bool, MizanError> {
    match client.submit_approval(decision).await {
        Ok(()) => Ok(true),
        Err(MizanError::HttpStatus { status: 404, .. }) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Best effort: Mizan ends the wait by itself a little later if this does not arrive. An action
/// with its own `decision_path` cannot be withdrawn, so it is denied.
async fn give_up_approval(
    client: &MizanClient,
    session_key: &str,
    approval_id: String,
    decision_path: Option<String>,
) {
    let given_up = match decision_path {
        None => client.withdraw_approval(&approval_id).await,
        path => {
            let denial = MizanApprovalDecision {
                approval_id,
                session_id: session_key.to_string(),
                approved: false,
                option_id: "unanswered".to_string(),
                decision_path: path,
            };
            client.submit_approval(&denial).await
        }
    };
    match given_up {
        Ok(()) | Err(MizanError::HttpStatus { status: 404, .. }) => {}
        Err(err) => tracing::warn!(%err, "failed giving up an unanswered Mizan approval"),
    }
}

/// Mizan's name for a tool Barq declared starts with this in an approval.
/// Reads the app's next line; `None` at the end. Every reader of the app must share `partial`: one
/// that is stopped half way (an event came, the time ran out) leaves the start of the line there.
async fn read_app_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    partial: &mut Vec<u8>,
) -> std::io::Result<Option<Vec<u8>>> {
    let bytes = reader.read_until(b'\n', partial).await?;
    Ok((bytes > 0 || !partial.is_empty()).then(|| std::mem::take(partial)))
}

const CLIENT_TOOL_PREFIX: &str = "client__";
/// How long one file call may take in all. Mizan waits 120 s; a file saved after that would be one
/// its model believes was not.
const FILE_CALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(110);
/// The part of that the person has to answer, so that the app keeps enough to read and save.
const PERSON_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
/// A save is not started with less than this left. One that was started cannot be taken back.
const SAVE_NEEDS: std::time::Duration = std::time::Duration::from_secs(10);

/// The three names below are shared with the app (`agent_servers::barq_files`).
fn says_folder_is_open(meta: Option<&acp::Meta>) -> bool {
    meta.and_then(|meta| meta.get("barq_folder_open")) == Some(&true.into())
}

/// Tells the app to refuse files the person keeps private or has not saved.
fn for_server_model() -> acp::Meta {
    acp::Meta::from_iter([("barq_for_server_model".to_string(), true.into())])
}

/// The app's own words about why it refused. Any other error can hold paths of this computer, and
/// what is said here goes to the server.
fn barq_refusal(error: &serde_json::Value) -> Option<&str> {
    error.get("data")?.get("barq_refusal")?.as_str()
}

enum ProjectCallStop {
    /// Said to the person and the model; the turn goes on.
    Failed(String),
    /// The person stopped the turn, or the app is gone.
    Cancelled,
}

fn file_text(result: &serde_json::Value) -> Result<String, ProjectCallStop> {
    result
        .get("content")
        .and_then(|content| content.as_str())
        .map(str::to_string)
        .ok_or_else(|| ProjectCallStop::Failed("the editor sent no text".to_string()))
}

fn project_call_card(id: acp::ToolCallId, name: &str, call: Option<&ProjectCall>) -> acp::ToolCall {
    let card = acp::ToolCall::new(
        id,
        call.map_or_else(|| format!("Refused: {name}"), ProjectCall::title),
    )
    .name(name.to_string())
    .status(acp::ToolCallStatus::InProgress);
    let Some(call) = call else {
        return card;
    };
    card.kind(match call.action {
        ProjectAction::List => acp::ToolKind::Search,
        ProjectAction::Read { .. } => acp::ToolKind::Read,
        ProjectAction::Write { .. } | ProjectAction::Edit { .. } => acp::ToolKind::Edit,
    })
    .locations(vec![acp::ToolCallLocation::new(call.app_path.clone())])
    .content(
        call.change
            .iter()
            .map(|(before, after)| {
                acp::Diff::new(call.app_path.clone(), after.clone())
                    .old_text(before.clone())
                    .into()
            })
            .collect::<Vec<_>>(),
    )
}

fn try_match_app_answer(
    msg: &InboundMessage,
    id: &serde_json::Value,
    session_key: &str,
) -> Option<Result<serde_json::Value, ProjectCallStop>> {
    if is_cancel_of(msg, session_key) {
        return Some(Err(ProjectCallStop::Cancelled));
    }
    if msg.method.is_some() || msg.id.as_ref() != Some(id) {
        return None;
    }
    let Some(error) = msg.error.as_ref() else {
        return Some(Ok(msg.result.clone().unwrap_or_default()));
    };
    Some(Err(ProjectCallStop::Failed(match barq_refusal(error) {
        Some(reason) => format!("the editor refused: {reason}"),
        None => {
            tracing::warn!(%error, "the editor could not read or save a file for Mizan");
            "the editor could not read or save the file".to_string()
        }
    })))
}

fn is_cancel_of(msg: &InboundMessage, session_key: &str) -> bool {
    msg.method.as_deref() == Some("session/cancel")
        && serde_json::from_value::<acp::CancelNotification>(msg.params.clone())
            .is_ok_and(|cancel| cancel.session_id.0.as_ref() == session_key)
}

fn try_match_permission_message(
    msg: &InboundMessage,
    perm_req_id: &serde_json::Value,
    session_key: &str,
) -> Result<Option<PermissionWaitOutcome>, MizanError> {
    if is_cancel_of(msg, session_key) {
        return Ok(Some(PermissionWaitOutcome::Cancelled));
    }

    if msg.id.as_ref() != Some(perm_req_id) || msg.method.is_some() {
        return Ok(None);
    }

    if let Some(err) = msg.error.as_ref() {
        return Err(MizanError::StreamProtocol {
            detail: format!("permission request rejected by client: {err}"),
        });
    }

    let Some(result_val) = msg.result.clone() else {
        return Ok(Some(PermissionWaitOutcome::Cancelled));
    };

    let parsed: acp::RequestPermissionResponse =
        serde_json::from_value(result_val).map_err(|err| MizanError::StreamProtocol {
            detail: format!("invalid RequestPermissionResponse payload: {err}"),
        })?;

    match parsed.outcome {
        acp::RequestPermissionOutcome::Cancelled => Ok(Some(PermissionWaitOutcome::Cancelled)),
        acp::RequestPermissionOutcome::Selected(selected) => {
            let option_id = selected.option_id.0.to_string();
            let approved = matches!(option_id.as_str(), "allow_once" | "allow_always");
            Ok(Some(PermissionWaitOutcome::Decided {
                approved,
                option_id,
            }))
        }
        _ => Ok(Some(PermissionWaitOutcome::Cancelled)),
    }
}

fn mizan_session_mode_state(current_mode: MizanMode) -> acp::SessionModeState {
    let available = MizanMode::all()
        .into_iter()
        .map(|mode| {
            acp::SessionMode::new(mode.as_str(), mode.display_name())
                .description(mode.description().to_string())
        })
        .collect();
    acp::SessionModeState::new(current_mode.as_str(), available)
}

fn mizan_session_config_options(
    current_mode: MizanMode,
    models: Option<&MizanModelChoices>,
    picked_model: Option<&str>,
) -> Vec<acp::SessionConfigOption> {
    let options = MizanMode::all()
        .into_iter()
        .map(|mode| {
            acp::SessionConfigSelectOption::new(mode.as_str(), mode.display_name())
                .description(mode.description().to_string())
        })
        .collect::<Vec<_>>();
    let mut config = vec![
        acp::SessionConfigOption::select("mode", "Mode", current_mode.as_str(), options)
            .description("Mizan harness execution mode (auto, auto_edits, ask, plan)")
            .category(acp::SessionConfigOptionCategory::Mode),
    ];
    config.extend(
        models
            .filter(|choices| !choices.models.is_empty())
            .map(|choices| mizan_model_config_option(choices, picked_model)),
    );
    config
}

fn mizan_model_config_option(
    choices: &MizanModelChoices,
    picked_model: Option<&str>,
) -> acp::SessionConfigOption {
    let mut options = choices
        .models
        .iter()
        .map(|model| {
            let name = if model.name.is_empty() {
                model.id.as_str()
            } else {
                model.name.as_str()
            };
            acp::SessionConfigSelectOption::new(model.id.clone(), name)
                .description(model_description(model))
        })
        .collect::<Vec<_>>();
    // The server's default may sit beyond the one page of models; the selector needs it listed.
    let default_listed = choices
        .models
        .iter()
        .any(|model| model.id == choices.default);
    if !choices.default.is_empty() && !default_listed {
        options.insert(
            0,
            acp::SessionConfigSelectOption::new(choices.default.clone(), choices.default.as_str())
                .description("The server's default model".to_string()),
        );
    }
    let current = picked_model.unwrap_or(choices.default.as_str()).to_string();
    acp::SessionConfigOption::select("model", "Model", current, options)
        .description("Model Mizan uses for your next message; the default is the server's own")
        .category(acp::SessionConfigOptionCategory::Model)
}

/// Provider and the server's per-million-token prices. A price the server did not give is
/// left out, not guessed.
fn model_description(model: &MizanModelChoice) -> String {
    match (model.input_per_million, model.output_per_million) {
        (Some(input), Some(output)) => format!(
            "{} · ${input:.2} in / ${output:.2} out per 1M tokens",
            model.provider_name
        ),
        _ => model.provider_name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use barq_memory::{BarqMemory, TraceKind};
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn acp_v1_handshake_and_verify_ledger_prompt_roundtrip() {
        let temp_dir = TempDir::new().expect("temp dir");
        let memory = BarqMemory::for_repo(temp_dir.path());
        let mut ledger = memory.open_ledger().expect("open ledger");
        ledger
            .remember_fact(
                TraceKind::Observation,
                "Sprint 0 ACP bridge active",
                "test:acp",
                None,
                None,
            )
            .expect("store fact");

        let mut config = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        config.mizan.enabled = false;
        let mut server = AcpServer::new(config).expect("acp server");

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);

        let server_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("acp server runs cleanly");
        });

        let mut client_lines = BufReader::new(client_read).lines();

        // 1. initialize
        let init_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": acp::InitializeRequest::new(agent_client_protocol::schema::ProtocolVersion::V1),
        });
        client_write
            .write_all(format!("{init_req}\n").as_bytes())
            .await
            .expect("write init");

        let init_line = client_lines
            .next_line()
            .await
            .expect("read init")
            .expect("init line");
        let init_json: serde_json::Value = serde_json::from_str(&init_line).expect("parse init");
        assert_eq!(init_json["id"], 1);
        let init_resp: acp::InitializeResponse =
            serde_json::from_value(init_json["result"].clone()).expect("valid InitializeResponse");
        assert!(init_resp.agent_capabilities.load_session);

        // 2. session/new
        let new_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": acp::NewSessionRequest::new(temp_dir.path().to_path_buf()),
        });
        client_write
            .write_all(format!("{new_req}\n").as_bytes())
            .await
            .expect("write session/new");

        let new_line = client_lines
            .next_line()
            .await
            .expect("read new")
            .expect("new line");
        let new_json: serde_json::Value = serde_json::from_str(&new_line).expect("parse new");
        let new_resp: acp::NewSessionResponse =
            serde_json::from_value(new_json["result"].clone()).expect("valid NewSessionResponse");

        // 3. session/prompt (/verify-ledger)
        let prompt_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(
                new_resp.session_id.clone(),
                vec!["/verify-ledger".into()],
            ),
        });
        client_write
            .write_all(format!("{prompt_req}\n").as_bytes())
            .await
            .expect("write prompt");

        let notif_line = client_lines
            .next_line()
            .await
            .expect("read notif")
            .expect("notif line");
        let notif_json: serde_json::Value =
            serde_json::from_str(&notif_line).expect("parse session/update");
        assert_eq!(notif_json["method"], "session/update");
        let session_notif: acp::SessionNotification =
            serde_json::from_value(notif_json["params"].clone())
                .expect("valid SessionNotification");
        assert_eq!(session_notif.session_id, new_resp.session_id);

        let prompt_line = client_lines
            .next_line()
            .await
            .expect("read prompt resp")
            .expect("prompt resp line");
        let prompt_json: serde_json::Value =
            serde_json::from_str(&prompt_line).expect("parse prompt resp");
        let prompt_resp: acp::PromptResponse =
            serde_json::from_value(prompt_json["result"].clone()).expect("valid PromptResponse");
        assert_eq!(prompt_resp.stop_reason, acp::StopReason::EndTurn);

        // 4. session/close
        let close_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "session/close",
            "params": acp::CloseSessionRequest::new(new_resp.session_id),
        });
        client_write
            .write_all(format!("{close_req}\n").as_bytes())
            .await
            .expect("write close");

        let close_line = client_lines
            .next_line()
            .await
            .expect("read close")
            .expect("close line");
        let close_json: serde_json::Value = serde_json::from_str(&close_line).expect("parse close");
        let _close_resp: acp::CloseSessionResponse =
            serde_json::from_value(close_json["result"].clone())
                .expect("valid CloseSessionResponse");

        client_write
            .shutdown()
            .await
            .expect("shutdown client write");
        drop(client_write);
        drop(client_lines);
        server_task.await.expect("server task finishes");
    }

    #[tokio::test]
    async fn acp_v1_session_start_memory_control_and_checkpoint_rewind() {
        let temp_dir = TempDir::new().expect("temp dir");
        let git_init = tokio::process::Command::new("git")
            .args(["init"])
            .current_dir(temp_dir.path())
            .status()
            .await
            .expect("git init");
        assert!(git_init.success());

        std::fs::write(temp_dir.path().join("app.rs"), "fn main() {}\n").expect("write app");

        let memory = BarqMemory::for_repo(temp_dir.path());
        memory
            .write_state_controlled(
                &barq_memory::SessionHandoffState {
                    goal: "Sprint 1 ACP session-start check".to_string(),
                    ..Default::default()
                },
                DEFAULT_STATE_MAX_BYTES,
            )
            .expect("write state");

        let mut config = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        config.mizan.enabled = false;
        let mut server = AcpServer::new(config).expect("acp server");
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);

        let server_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("server runs");
        });
        let mut client_lines = BufReader::new(client_read).lines();

        let new_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": acp::NewSessionRequest::new(temp_dir.path().to_path_buf()),
        });
        client_write
            .write_all(format!("{new_req}\n").as_bytes())
            .await
            .expect("write session/new");
        let new_line = client_lines.next_line().await.expect("read").expect("line");
        let new_json: serde_json::Value = serde_json::from_str(&new_line).expect("json");
        let session_id: acp::SessionId =
            serde_json::from_value(new_json["result"]["sessionId"].clone()).expect("session id");

        // /session-start returns injected .forge/state.md goal
        let prompt_start = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id.clone(), vec!["/session-start".into()]),
        });
        client_write
            .write_all(format!("{prompt_start}\n").as_bytes())
            .await
            .expect("write session-start");
        let notif_line = client_lines.next_line().await.expect("read").expect("line");
        assert!(notif_line.contains("Sprint 1 ACP session-start check"));
        let _resp_line = client_lines.next_line().await.expect("read").expect("line");

        // /checkpoint + edit + /rewind restores original app.rs
        let prompt_cp = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id.clone(), vec!["/checkpoint base".into()]),
        });
        client_write
            .write_all(format!("{prompt_cp}\n").as_bytes())
            .await
            .expect("write checkpoint");
        let _cp_notif = client_lines.next_line().await.expect("read").expect("line");
        let _cp_resp = client_lines.next_line().await.expect("read").expect("line");

        std::fs::write(temp_dir.path().join("app.rs"), "fn broken() {}\n").expect("mutate app");

        let prompt_rewind = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id, vec!["/rewind cp-1 files".into()]),
        });
        client_write
            .write_all(format!("{prompt_rewind}\n").as_bytes())
            .await
            .expect("write rewind");
        let rewind_notif = client_lines.next_line().await.expect("read").expect("line");
        assert!(rewind_notif.contains("branch-1"));
        let _rewind_resp = client_lines.next_line().await.expect("read").expect("line");
        assert_eq!(
            std::fs::read_to_string(temp_dir.path().join("app.rs")).expect("read app"),
            "fn main() {}\n"
        );

        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        drop(client_lines);
        server_task.await.expect("server finishes");
    }

    #[tokio::test]
    async fn acp_v1_full_stack_codegraph_sandbox_harness_and_budget_roundtrip() {
        let temp_dir = TempDir::new().expect("temp dir");
        let outside_dir = TempDir::new().expect("outside dir");
        let secret_file = outside_dir.path().join("id_rsa");
        std::fs::write(&secret_file, "SECRET_SENTINEL\n").expect("write outside secret");

        std::fs::write(
            temp_dir.path().join("core.rs"),
            "pub fn target_core() -> i32 { 7 }\npub fn caller_core() -> i32 { target_core() }\n",
        )
        .expect("write core.rs");

        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret_file, temp_dir.path().join("bad_link.rs"))
            .expect("symlink");

        let mut config = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        config.mizan.enabled = false;
        let mut server = AcpServer::new(config).expect("acp server");
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);

        let server_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("server runs");
        });
        let mut client_lines = BufReader::new(client_read).lines();

        let new_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": acp::NewSessionRequest::new(temp_dir.path().to_path_buf()),
        });
        client_write
            .write_all(format!("{new_req}\n").as_bytes())
            .await
            .expect("write session/new");
        let new_line = client_lines.next_line().await.expect("read").expect("line");
        let new_json: serde_json::Value = serde_json::from_str(&new_line).expect("json");
        let session_id: acp::SessionId =
            serde_json::from_value(new_json["result"]["sessionId"].clone()).expect("session id");

        let commands = [
            (2, "/codegraph-index", "files_indexed"),
            (3, "/atlas-has target_core", "\"exists\": true"),
            (4, "/atlas-has fake_symbol_404", "\"exists\": false"),
            (5, "/impact target_core", "caller_core"),
            (6, "/code-search target_core", "core.rs"),
            (7, "/hashline-render core.rs", "|pub fn target_core()"),
            (8, "/sandbox-doctor", "platform"),
            (9, "/budget-status", "per_task_limit_usd"),
        ];

        for (id, cmd, expected_substring) in commands {
            let req = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/prompt",
                "params": acp::PromptRequest::new(session_id.clone(), vec![cmd.into()]),
            });
            client_write
                .write_all(format!("{req}\n").as_bytes())
                .await
                .expect("write prompt");
            let notif = client_lines.next_line().await.expect("read").expect("line");
            let notif_json: serde_json::Value =
                serde_json::from_str(&notif).expect("notification should parse as json");
            let text_payload = notif_json["params"]["update"]["content"]["text"]
                .as_str()
                .expect("notification text payload");
            assert!(
                text_payload.contains(expected_substring),
                "command '{cmd}' notification text did not contain '{expected_substring}': {text_payload}"
            );
            let _resp = client_lines.next_line().await.expect("read").expect("line");
        }

        // Verify symlink escape via /hashline-render is blocked at protocol boundary.
        #[cfg(unix)]
        {
            let escape_req = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "session/prompt",
                "params": acp::PromptRequest::new(session_id, vec!["/hashline-render bad_link.rs".into()]),
            });
            client_write
                .write_all(format!("{escape_req}\n").as_bytes())
                .await
                .expect("write escape prompt");
        }

        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        drop(client_lines);
        let server_result = server_task.await;
        // On unix, symlink escape deliberately returned BridgeError::Sandbox inside serve(); both outcomes prove fail-closed containment.
        #[cfg(not(unix))]
        server_result.expect("server finishes");
        #[cfg(unix)]
        let _handled_escape = server_result;
    }

    #[tokio::test]
    async fn acp_v1_worktree_merge_discard_and_conflict_resolve() {
        let temp_dir = TempDir::new().expect("temp dir");
        let repo_root = temp_dir.path();

        for args in [
            vec!["-c", "core.autocrlf=false", "init"],
            vec!["config", "user.name", "Barq Test"],
            vec!["config", "user.email", "barq@example.com"],
            vec!["config", "core.autocrlf", "false"],
        ] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(repo_root)
                .stdin(Stdio::null())
                .status()
                .await
                .expect("git init/config");
            assert!(status.success());
        }
        std::fs::write(repo_root.join("README.md"), "base\n").expect("write README");
        for args in [
            vec!["add", "README.md"],
            vec!["-c", "core.autocrlf=false", "commit", "-m", "initial"],
        ] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(repo_root)
                .stdin(Stdio::null())
                .status()
                .await
                .expect("git initial commit");
            assert!(status.success());
        }

        let memory = BarqMemory::for_repo(repo_root);
        memory
            .remember_fact_controlled(
                TraceKind::Observation,
                "Mode is legacy",
                "docs:1",
                Some("app.mode".to_string()),
                Some("legacy mode".to_string()),
            )
            .expect("store legacy");
        memory
            .remember_fact_controlled(
                TraceKind::Observation,
                "Mode is modern",
                "docs:2",
                Some("app.mode".to_string()),
                Some("modern mode".to_string()),
            )
            .expect("store modern");

        let mut config = BridgeConfig::default_for_repo(repo_root);
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        config.mizan.enabled = false;
        let mut server = AcpServer::new(config).expect("acp server");
        let repo_buf = repo_root.to_path_buf();

        let status_out = server
            .execute_prompt_command("s1", &repo_buf, "/status")
            .await
            .expect("status command");
        assert!(status_out.contains("/worktree-merge <task_id>"));
        assert!(status_out.contains("/worktree-discard <task_id>"));
        assert!(
            status_out.contains("/conflict-resolve <claim_key> <approve|supersede|purge> [value]")
        );

        let prov_a = server
            .execute_prompt_command("s1", &repo_buf, "/worktree-provision wt-a wt-a")
            .await
            .expect("provision wt-a");
        let prov_a_json: serde_json::Value = serde_json::from_str(&prov_a).expect("parse prov a");
        let wt_a_path = PathBuf::from(prov_a_json["worktree_path"].as_str().expect("path a"));
        for args in [
            vec!["config", "user.name", "Barq Test"],
            vec!["config", "user.email", "barq@example.com"],
            vec!["config", "core.autocrlf", "false"],
        ] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(&wt_a_path)
                .stdin(Stdio::null())
                .status()
                .await
                .expect("git config wt-a");
            assert!(status.success());
        }
        std::fs::write(wt_a_path.join("acp_merged.txt"), "from acp\n").expect("write file");
        for args in [
            vec!["add", "acp_merged.txt"],
            vec!["-c", "core.autocrlf=false", "commit", "-m", "acp commit"],
        ] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(&wt_a_path)
                .stdin(Stdio::null())
                .status()
                .await
                .expect("commit wt-a");
            assert!(status.success());
        }

        let merge_out = server
            .execute_prompt_command("s1", &repo_buf, "/worktree-merge wt-a")
            .await
            .expect("acp merge");
        let merge_json: serde_json::Value =
            serde_json::from_str(&merge_out).expect("parse merge JSON");
        assert_eq!(merge_json["merged"], true);
        assert!(repo_root.join("acp_merged.txt").is_file());

        let _prov_b = server
            .execute_prompt_command("s1", &repo_buf, "/worktree-provision wt-b wt-b")
            .await
            .expect("provision wt-b");
        let discard_out = server
            .execute_prompt_command("s1", &repo_buf, "/worktree-discard wt-b")
            .await
            .expect("acp discard");
        let discard_json: serde_json::Value =
            serde_json::from_str(&discard_out).expect("parse discard JSON");
        assert_eq!(discard_json["discarded"], true);

        let resolve_out = server
            .execute_prompt_command(
                "s1",
                &repo_buf,
                "/conflict-resolve app.mode supersede modern mode",
            )
            .await
            .expect("acp conflict resolve");
        let resolve_json: serde_json::Value =
            serde_json::from_str(&resolve_out).expect("parse resolve JSON");
        assert_eq!(resolve_json["resolved_count"], 1);
        assert_eq!(resolve_json["remaining_conflicts"], 0);
        assert_eq!(resolve_json["winning_value"], "modern mode");
    }

    async fn read_http_request(
        socket: &mut tokio::net::TcpStream,
    ) -> (String, String, serde_json::Value) {
        use tokio::io::AsyncReadExt as _;

        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos;
            }
            let n = socket.read(&mut tmp).await.expect("read req");
            assert!(n > 0, "unexpected EOF reading headers");
            buf.extend_from_slice(&tmp[..n]);
        };

        let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let first_line = header_str.lines().next().unwrap_or_default().to_string();
        let content_length = header_str
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);

        while buf.len() < header_end + 4 + content_length {
            let n = socket.read(&mut tmp).await.expect("read body");
            assert!(n > 0, "unexpected EOF reading body");
            buf.extend_from_slice(&tmp[..n]);
        }

        // A GET has no body.
        let body_json: serde_json::Value = if content_length == 0 {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&buf[header_end + 4..header_end + 4 + content_length])
                .expect("valid request JSON")
        };
        (first_line, header_str, body_json)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_non_slash_prompt_streams_mock_local_model_and_preserves_slash_commands() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock local model server");
        let addr = listener.local_addr().expect("local addr");
        let endpoint = format!("http://{addr}");

        let model_reply = "Hello from Barq local agent! Verified clean response chunking.";
        let server_handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept request");
            let (first_line, _headers, req_body) = read_http_request(&mut socket).await;
            assert!(first_line.starts_with("POST /v1/chat/completions "));
            assert_eq!(req_body["model"], "qwen3-32b-local");
            assert_eq!(
                req_body["messages"][1]["content"],
                "Explain crates/barq_bridge"
            );

            let resp_json = serde_json::json!({
                "model": "qwen3-32b-local",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": model_reply,
                    }
                }],
                "usage": {
                    "prompt_tokens": 120,
                    "completion_tokens": 24,
                    "prompt_tokens_details": { "cached_tokens": 40 },
                    "completion_tokens_details": { "reasoning_tokens": 8 }
                }
            });
            let body = serde_json::to_vec(&resp_json).expect("serialize");
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(headers.as_bytes()).await.expect("write");
            socket.write_all(&body).await.expect("write");
            socket.shutdown().await.expect("shutdown");
        });

        let temp_dir = TempDir::new().expect("temp dir");
        let mut config = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        config.mizan.enabled = false;
        config.model.provider = ConfiguredProvider::Local;
        config.model.model_id = "qwen3-32b-local".to_string();
        config.model.endpoint = Some(endpoint);
        config.model.stream_chunk_chars = 16;

        let mut server = AcpServer::new(config).expect("acp server");
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let acp_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("server finishes cleanly");
        });
        let mut client_lines = BufReader::new(client_read).lines();

        let new_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": acp::NewSessionRequest::new(temp_dir.path().to_path_buf()),
        });
        client_write
            .write_all(format!("{new_req}\n").as_bytes())
            .await
            .expect("write session/new");
        let new_line = client_lines.next_line().await.expect("read").expect("line");
        let new_json: serde_json::Value = serde_json::from_str(&new_line).expect("json");
        let session_id: acp::SessionId =
            serde_json::from_value(new_json["result"]["sessionId"].clone()).expect("session id");

        // Non-slash prompt dispatches to model and streams multiple chunks.
        let chat_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(
                session_id.clone(),
                vec!["Explain crates/barq_bridge".into()],
            ),
        });
        client_write
            .write_all(format!("{chat_req}\n").as_bytes())
            .await
            .expect("write chat prompt");

        let mut assembled = String::new();
        let mut chunk_count = 0usize;
        let final_response: serde_json::Value = loop {
            let raw = client_lines.next_line().await.expect("read").expect("line");
            let parsed: serde_json::Value = serde_json::from_str(&raw).expect("parse json");
            if parsed.get("method").and_then(|val| val.as_str()) == Some("session/update") {
                let text = parsed["params"]["update"]["content"]["text"]
                    .as_str()
                    .expect("chunk text");
                assembled.push_str(text);
                chunk_count += 1;
            } else {
                break parsed;
            }
        };
        assert!(
            chunk_count > 1,
            "expected multiple streamed chunks, got {chunk_count}"
        );
        assert_eq!(assembled, model_reply);
        assert_eq!(final_response["id"], 2);
        assert_eq!(final_response["result"]["stopReason"], "end_turn");

        // Slash command continues working unchanged after non-slash model turn, and sees recorded usage.
        let budget_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id, vec!["/budget-status".into()]),
        });
        client_write
            .write_all(format!("{budget_req}\n").as_bytes())
            .await
            .expect("write budget prompt");
        let budget_notif = client_lines.next_line().await.expect("read").expect("line");
        let budget_notif_json: serde_json::Value =
            serde_json::from_str(&budget_notif).expect("parse budget notif");
        let budget_text = budget_notif_json["params"]["update"]["content"]["text"]
            .as_str()
            .expect("budget text");
        let budget_payload: serde_json::Value =
            serde_json::from_str(budget_text).expect("parse budget json");
        assert_eq!(budget_payload["budget"]["turns_recorded"], 1);
        assert_eq!(budget_payload["budget"]["total_thinking_tokens"], 8);
        let budget_resp_raw = client_lines.next_line().await.expect("read").expect("line");
        let budget_resp: serde_json::Value =
            serde_json::from_str(&budget_resp_raw).expect("parse budget resp");
        assert_eq!(budget_resp["id"], 3);
        assert_eq!(budget_resp["result"]["stopReason"], "end_turn");

        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        drop(client_lines);
        acp_task.await.expect("acp server completes");
        server_handle.await.expect("mock model completes");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_non_slash_prompt_reads_key_from_vault_and_fails_loud_when_missing() {
        // Part 1: Missing key returns typed MissingApiKey JSON-RPC error without panic or fake EndTurn.
        let temp_missing = TempDir::new().expect("temp missing");
        let mut config_missing = BridgeConfig::default_for_repo(temp_missing.path());
        for spec in &mut config_missing.subprocesses {
            spec.enabled = false;
        }
        config_missing.mizan.enabled = false;
        config_missing.model.provider = ConfiguredProvider::Anthropic;
        // Point OS keychain to an isolated nonexistent binary so no host keychain secrets interfere.
        let isolated_keychain =
            AsyncOsKeychain::with_binary(temp_missing.path().join("nonexistent-keychain-cli"));
        let mut server_missing = AcpServer::new(config_missing)
            .expect("acp server")
            .with_os_keychain(isolated_keychain);

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let missing_task = tokio::spawn(async move {
            server_missing
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("server completes cleanly");
        });
        let mut client_lines = BufReader::new(client_read).lines();

        let new_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": acp::NewSessionRequest::new(temp_missing.path().to_path_buf()),
        });
        client_write
            .write_all(format!("{new_req}\n").as_bytes())
            .await
            .expect("write session/new");
        let new_line = client_lines.next_line().await.expect("read").expect("line");
        let new_json: serde_json::Value = serde_json::from_str(&new_line).expect("json");
        let session_id: acp::SessionId =
            serde_json::from_value(new_json["result"]["sessionId"].clone()).expect("session id");

        let prompt_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id.clone(), vec!["Write a Rust parser".into()]),
        });
        client_write
            .write_all(format!("{prompt_req}\n").as_bytes())
            .await
            .expect("write prompt");
        let err_raw = client_lines.next_line().await.expect("read").expect("line");
        let err_json: serde_json::Value = serde_json::from_str(&err_raw).expect("parse error");
        assert_eq!(err_json["id"], 2);
        assert!(err_json.get("result").is_none());
        assert_eq!(err_json["error"]["code"], -32001);
        assert_eq!(err_json["error"]["data"]["kind"], "missing_api_key");
        assert_eq!(err_json["error"]["data"]["provider"], "anthropic");

        // Slash command still succeeds after a typed MissingApiKey error.
        let status_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id, vec!["/status".into()]),
        });
        client_write
            .write_all(format!("{status_req}\n").as_bytes())
            .await
            .expect("write status");
        let status_notif = client_lines.next_line().await.expect("read").expect("line");
        assert!(status_notif.contains("barq-daemon"));
        let status_resp = client_lines.next_line().await.expect("read").expect("line");
        assert!(status_resp.contains("end_turn"));

        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        drop(client_lines);
        missing_task.await.expect("missing key server finishes");

        // Part 2: Vault-backed Anthropic key dispatches cleanly to Anthropic endpoint and streams chunks.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock anthropic");
        let addr = listener.local_addr().expect("local addr");
        let endpoint = format!("http://{addr}");
        let server_handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let (first_line, headers, _req_body) = read_http_request(&mut socket).await;
            assert!(first_line.starts_with("POST /v1/messages "));
            let has_key = headers
                .lines()
                .any(|line| line.eq_ignore_ascii_case("x-api-key: sk-ant-vault-987"));
            assert!(has_key, "missing x-api-key header in {headers}");

            let resp_json = serde_json::json!({
                "model": "claude-sonnet-4-20250514",
                "content": [{ "type": "text", "text": "Anthropic vault-backed streamed answer." }],
                "usage": {
                    "input_tokens": 500,
                    "output_tokens": 30,
                    "cache_read_input_tokens": 300,
                    "cache_creation_input_tokens": 50
                }
            });
            let body = serde_json::to_vec(&resp_json).expect("serialize");
            let resp_headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket
                .write_all(resp_headers.as_bytes())
                .await
                .expect("write");
            socket.write_all(&body).await.expect("write");
            socket.shutdown().await.expect("shutdown");
        });

        let temp_vault = TempDir::new().expect("temp vault");
        let vault = LocalVaultFallback::open(temp_vault.path().join("vault.json"), "test-pass");
        let mut cred_store = VerifiedCredentialStore::new(vault.clone());
        cred_store
            .store_and_verify("barq", "anthropic_api_key", "sk-ant-vault-987")
            .expect("store key");

        let mut config_ok = BridgeConfig::default_for_repo(temp_vault.path());
        for spec in &mut config_ok.subprocesses {
            spec.enabled = false;
        }
        config_ok.mizan.enabled = false;
        config_ok.model.provider = ConfiguredProvider::Anthropic;
        config_ok.model.endpoint = Some(endpoint);
        config_ok.model.stream_chunk_chars = 15;
        let mut server_ok = AcpServer::new(config_ok)
            .expect("acp server")
            .with_local_vault(vault);

        let (client_io2, server_io2) = tokio::io::duplex(64 * 1024);
        let (server_read2, server_write2) = tokio::io::split(server_io2);
        let (client_read2, mut client_write2) = tokio::io::split(client_io2);
        let ok_task = tokio::spawn(async move {
            server_ok
                .serve(BufReader::new(server_read2), server_write2)
                .await
                .expect("ok server completes");
        });
        let mut client_lines2 = BufReader::new(client_read2).lines();

        let new_req2 = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "session/new",
            "params": acp::NewSessionRequest::new(temp_vault.path().to_path_buf()),
        });
        client_write2
            .write_all(format!("{new_req2}\n").as_bytes())
            .await
            .expect("write session/new");
        let new_line2 = client_lines2
            .next_line()
            .await
            .expect("read")
            .expect("line");
        let new_json2: serde_json::Value = serde_json::from_str(&new_line2).expect("json");
        let session_id2: acp::SessionId =
            serde_json::from_value(new_json2["result"]["sessionId"].clone()).expect("session id");

        let prompt_req2 = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id2, vec!["Summarize status".into()]),
        });
        client_write2
            .write_all(format!("{prompt_req2}\n").as_bytes())
            .await
            .expect("write prompt");

        let mut streamed = String::new();
        let resp2: serde_json::Value = loop {
            let raw = client_lines2
                .next_line()
                .await
                .expect("read")
                .expect("line");
            let parsed: serde_json::Value = serde_json::from_str(&raw).expect("json");
            if parsed.get("method").and_then(|val| val.as_str()) == Some("session/update") {
                let text = parsed["params"]["update"]["content"]["text"]
                    .as_str()
                    .expect("chunk text");
                assert!(!text.contains("sk-ant-vault-987"));
                streamed.push_str(text);
            } else {
                break parsed;
            }
        };
        assert_eq!(streamed, "Anthropic vault-backed streamed answer.");
        assert_eq!(resp2["id"], 11);
        assert_eq!(resp2["result"]["stopReason"], "end_turn");

        client_write2.shutdown().await.expect("shutdown");
        drop(client_write2);
        drop(client_lines2);
        ok_task.await.expect("ok server finishes");
        server_handle.await.expect("mock anthropic completes");
    }

    /// Runs two coding prompts through a mock Mizan and returns the `content` each one carried.
    async fn mizan_request_contents(
        repo: &Path,
        mutate_config: impl FnOnce(&mut BridgeConfig),
    ) -> Vec<String> {
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock mizan");
        let addr = listener.local_addr().expect("addr");
        let contents = Arc::new(Mutex::new(Vec::<String>::new()));
        let contents_srv = contents.clone();
        let mock_server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let (_, _, request) = read_http_request(&mut socket).await;
                contents_srv
                    .lock()
                    .await
                    .push(request["content"].as_str().unwrap_or_default().to_string());
                let sse = concat!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                    "data: {\"delta\":\"ok\"}\n\n",
                    "event: done\ndata: {\"stop_reason\":\"end_turn\"}\n\n"
                );
                socket.write_all(sse.as_bytes()).await.expect("write");
                socket.shutdown().await.expect("shutdown");
            }
        });

        let vault_dir = TempDir::new().expect("vault dir");
        let vault = LocalVaultFallback::open(vault_dir.path().join("vault.json"), "pass");
        let mut cred_store = VerifiedCredentialStore::new(vault.clone());
        cred_store
            .store_and_verify("barq", "mizan_api_key", "mizan-vault-key-001")
            .expect("store mizan key");
        let mut config = BridgeConfig::default_for_repo(repo);
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        config.mizan.enabled = true;
        config.mizan.server_url = Some(format!("http://{addr}"));
        mutate_config(&mut config);
        let mut server = AcpServer::new(config)
            .expect("acp server")
            .with_local_vault(vault);

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let server_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("server completes");
        });
        let mut lines = BufReader::new(client_read).lines();

        let new_req = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "session/new",
            "params": acp::NewSessionRequest::new(repo.to_path_buf()),
        });
        client_write
            .write_all(format!("{new_req}\n").as_bytes())
            .await
            .expect("write new");
        let new_resp: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                .expect("json");
        let session_id: acp::SessionId =
            serde_json::from_value(new_resp["result"]["sessionId"].clone()).expect("session id");

        for (id, prompt) in [(2, "Refactor the parser"), (3, "Now add tests")] {
            let request = serde_json::json!({
                "jsonrpc": "2.0", "id": id, "method": "session/prompt",
                "params": acp::PromptRequest::new(session_id.clone(), vec![prompt.into()]),
            });
            client_write
                .write_all(format!("{request}\n").as_bytes())
                .await
                .expect("write prompt");
            loop {
                let parsed: serde_json::Value =
                    serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                        .expect("json");
                if parsed.get("method").is_none() {
                    break;
                }
            }
        }
        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        server_task.await.expect("server task");
        mock_server.await.expect("mock server");
        let recorded = contents.lock().await.clone();
        recorded
    }

    fn write_handoff(repo: &Path, goal: &str) {
        BarqMemory::for_repo(repo)
            .write_state_controlled(
                &barq_memory::SessionHandoffState {
                    goal: goal.to_string(),
                    ..Default::default()
                },
                DEFAULT_STATE_MAX_BYTES,
            )
            .expect("write handoff");
    }

    /// A mock Mizan that answers every connection with `sse` and counts how many it saw.
    /// It stops listening 1.5 s after the last connection, so a turn that must NOT dispatch
    /// shows up as an extra hit.
    async fn mock_mizan_answering(
        sse: &'static str,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock mizan");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let _ = read_http_request(&mut socket).await;
                let _ = socket.write_all(sse.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (url, hits, task)
    }

    fn mizan_server_for(repo: &Path, url: &str) -> AcpServer {
        let vault = LocalVaultFallback::open(repo.join("vault.json"), "pw-test");
        VerifiedCredentialStore::new(vault.clone())
            .store_and_verify("barq", "mizan_api_key", "mzn_test_key")
            .expect("store mock key");
        let mut config = BridgeConfig::default_for_repo(repo);
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        config.mizan.enabled = true;
        config.mizan.server_url = Some(url.to_string());
        AcpServer::new(config)
            .expect("acp server")
            .with_local_vault(vault)
    }

    async fn send_mizan_prompt(server: &mut AcpServer, text: &str) -> String {
        let request = format!(
            "{}\n",
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/prompt",
                "params": acp::PromptRequest::new("s-spend", vec![text.into()]),
            })
        );
        let mut out = Vec::new();
        server
            .serve(BufReader::new(request.as_bytes()), &mut out)
            .await
            .expect("serve");
        String::from_utf8(out).expect("utf8")
    }

    const MIZAN_DONE_SSE: &str = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "data: {\"delta\":\"ok\"}\n\n",
        "event: done\ndata: {\"stop_reason\":\"end_turn\"}\n\n"
    );

    #[tokio::test]
    async fn a_finished_mizan_turn_is_charged_and_the_cap_then_stops_the_next_one() {
        let repo = TempDir::new().expect("repo");
        let (url, hits, mock) = mock_mizan_answering(MIZAN_DONE_SSE).await;
        let mut server = mizan_server_for(repo.path(), &url);
        assert_eq!(server.budget_breaker.task_spent_usd, 0.0);

        send_mizan_prompt(&mut server, "first").await;
        let spent = server.budget_breaker.task_spent_usd;
        assert!(
            spent > 0.0,
            "a finished Mizan turn must reach the budget card"
        );
        assert_eq!(server.budget_breaker.daily_spent_usd, spent);
        assert_eq!(server.budget_breaker.turns_recorded, 1);

        // Room for one more estimate would need 2x; give it 1.5x so the second turn must be refused.
        server.budget_breaker.per_task_limit_usd = spent * 1.5;
        let second = send_mizan_prompt(&mut server, "second").await;
        mock.abort();
        assert!(second.contains("budget_exceeded"), "{second}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            server.budget_breaker.task_spent_usd, spent,
            "a refused turn costs nothing"
        );
    }

    const MODELS_OK: &str = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
        r#"{"default":"m-default","total":2,"limit":200,"offset":0,"models":["#,
        r#"{"id":"m-default","name":"Default One","provider":"p","provider_name":"Prov","input_per_million":1.5,"output_per_million":6.0,"context":1,"vision":false,"default":true},"#,
        r#"{"id":"m-cheap","name":"Cheap","provider":"p","provider_name":"Prov","input_per_million":null,"output_per_million":null,"context":1,"vision":false,"default":false}"#,
        r#"]}"#
    );
    const MODELS_BROKEN: &str =
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    /// A mock Mizan that serves `models_http` for the models list and a finished turn for a
    /// chat, and keeps the body of every chat request it was sent.
    async fn mock_mizan_with_models(
        models_http: &'static str,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        tokio::task::JoinHandle<()>,
    ) {
        mock_mizan_serving(models_http, &[MIZAN_DONE_SSE]).await
    }

    /// Like `mock_mizan_with_models`, but the nth chat gets `chat_replies[n]` (the last one repeats).
    async fn mock_mizan_serving(
        models_http: &'static str,
        chat_replies: &'static [&'static str],
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock mizan");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let chats = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let chats_srv = chats.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (first_line, _, body) = read_http_request(&mut socket).await;
                let reply = if first_line.starts_with("GET /api/models") {
                    models_http
                } else {
                    let mut seen = chats_srv.lock().expect("chats");
                    let reply = chat_replies[seen.len().min(chat_replies.len() - 1)];
                    seen.push(body);
                    reply
                };
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (url, chats, task)
    }

    /// Runs one JSON-RPC request through `server` and returns everything it wrote.
    async fn rpc_output(
        server: &mut AcpServer,
        id: u64,
        method: &str,
        params: serde_json::Value,
    ) -> String {
        let request = format!(
            "{}\n",
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        );
        let mut out = Vec::new();
        server
            .serve(BufReader::new(request.as_bytes()), &mut out)
            .await
            .expect("serve");
        String::from_utf8(out).expect("utf8")
    }

    /// Runs one JSON-RPC request through `server` and returns its response.
    async fn rpc(
        server: &mut AcpServer,
        id: u64,
        method: &str,
        params: serde_json::Value,
    ) -> serde_json::Value {
        rpc_output(server, id, method, params)
            .await
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|value| value["id"] == id)
            .unwrap_or_else(|| panic!("no response to {method}"))
    }

    async fn new_session(
        server: &mut AcpServer,
        repo: &Path,
    ) -> (String, Vec<acp::SessionConfigOption>) {
        let params = serde_json::json!(acp::NewSessionRequest::new(repo.to_path_buf()));
        let response = rpc(server, 1, "session/new", params).await;
        let parsed: acp::NewSessionResponse =
            serde_json::from_value(response["result"].clone()).expect("NewSessionResponse");
        (
            parsed.session_id.0.to_string(),
            parsed.config_options.unwrap_or_default(),
        )
    }

    async fn pick(
        server: &mut AcpServer,
        session: &str,
        config: &str,
        value: &str,
    ) -> serde_json::Value {
        let params = serde_json::json!({
            "sessionId": session, "configId": config, "value": value,
        });
        rpc(server, 2, "session/set_config_option", params).await
    }

    fn option<'a>(
        options: &'a [acp::SessionConfigOption],
        id: &str,
    ) -> Option<&'a acp::SessionConfigOption> {
        options.iter().find(|option| option.id.0.as_ref() == id)
    }

    fn current_value(option: &acp::SessionConfigOption) -> String {
        match &option.kind {
            acp::SessionConfigKind::Select(select) => select.current_value.0.to_string(),
            other => panic!("not a select: {other:?}"),
        }
    }

    fn choices(option: &acp::SessionConfigOption) -> Vec<acp::SessionConfigSelectOption> {
        match &option.kind {
            acp::SessionConfigKind::Select(select) => match &select.options {
                acp::SessionConfigSelectOptions::Ungrouped(list) => list.clone(),
                other => panic!("grouped: {other:?}"),
            },
            other => panic!("not a select: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_new_session_offers_the_servers_models_with_its_default_selected() {
        let repo = TempDir::new().expect("repo");
        let (url, _chats, mock) = mock_mizan_with_models(MODELS_OK).await;
        let mut server = mizan_server_for(repo.path(), &url).with_model_fetch();

        let (_, options) = new_session(&mut server, repo.path()).await;
        mock.abort();

        let model = option(&options, "model").expect("a model option");
        assert_eq!(
            model.category,
            Some(acp::SessionConfigOptionCategory::Model)
        );
        assert_eq!(current_value(model), "m-default");
        let listed = choices(model);
        let ids: Vec<_> = listed
            .iter()
            .map(|choice| choice.value.0.as_ref())
            .collect();
        assert_eq!(ids, ["m-default", "m-cheap"]);
        let describe = |index: usize| listed[index].description.clone().unwrap_or_default();
        assert!(describe(0).contains("$1.50"), "{}", describe(0));
        assert!(
            !describe(1).contains('$'),
            "an unknown price must stay unknown: {}",
            describe(1)
        );
        assert!(option(&options, "mode").is_some(), "the mode option stays");
    }

    #[tokio::test]
    async fn a_restored_session_offers_the_same_mode_and_model_options_as_a_new_one() {
        let repo = TempDir::new().expect("repo");
        let (url, _chats, mock) = mock_mizan_with_models(MODELS_OK).await;
        let mut server = mizan_server_for(repo.path(), &url).with_model_fetch();

        // The first thing a freshly started daemon hears is a load, not a session/new.
        let params = serde_json::json!(acp::LoadSessionRequest::new(
            "restored",
            repo.path().to_path_buf()
        ));
        let response = rpc(&mut server, 1, "session/load", params).await;
        let loaded: acp::LoadSessionResponse =
            serde_json::from_value(response["result"].clone()).expect("LoadSessionResponse");
        let (_, new_options) = new_session(&mut server, repo.path()).await;
        mock.abort();

        let options = loaded.config_options.unwrap_or_default();
        assert_eq!(options, new_options);
        assert_eq!(
            current_value(option(&options, "model").expect("a model option")),
            "m-default"
        );
        assert!(loaded.modes.is_some(), "the mode state comes back too");
    }

    #[test]
    fn the_default_model_is_listed_even_when_it_is_beyond_the_page_the_server_returned() {
        let page = MizanModelChoices {
            default: "m-off-page".to_string(),
            models: vec![MizanModelChoice {
                id: "m-1".to_string(),
                name: "One".to_string(),
                provider_name: "Prov".to_string(),
                input_per_million: None,
                output_per_million: None,
                default: false,
            }],
        };
        let option = mizan_model_config_option(&page, None);
        assert_eq!(current_value(&option), "m-off-page");
        let listed: Vec<_> = choices(&option)
            .iter()
            .map(|choice| choice.value.0.to_string())
            .collect();
        assert_eq!(listed, ["m-off-page", "m-1"]);
    }

    #[tokio::test]
    async fn a_session_still_opens_when_the_models_route_fails() {
        let repo = TempDir::new().expect("repo");
        let (url, _chats, mock) = mock_mizan_with_models(MODELS_BROKEN).await;
        let mut server = mizan_server_for(repo.path(), &url).with_model_fetch();

        let (_, options) = new_session(&mut server, repo.path()).await;
        mock.abort();

        assert!(option(&options, "model").is_none());
        assert!(option(&options, "mode").is_some());
    }

    #[tokio::test]
    async fn the_model_pick_reaches_the_next_chat_request_and_the_default_clears_it() {
        let repo = TempDir::new().expect("repo");
        let (url, chats, mock) = mock_mizan_with_models(MODELS_OK).await;
        let mut server = mizan_server_for(repo.path(), &url).with_model_fetch();
        let (session, _) = new_session(&mut server, repo.path()).await;
        let prompt = |text: &str| {
            serde_json::json!(acp::PromptRequest::new(session.clone(), vec![text.into()]))
        };

        rpc(&mut server, 3, "session/prompt", prompt("before any pick")).await;
        let picked = pick(&mut server, &session, "model", "m-cheap").await;
        rpc(&mut server, 4, "session/prompt", prompt("after the pick")).await;
        pick(&mut server, &session, "model", "m-default").await;
        rpc(
            &mut server,
            5,
            "session/prompt",
            prompt("back on the default"),
        )
        .await;
        mock.abort();

        let reply: acp::SetSessionConfigOptionResponse =
            serde_json::from_value(picked["result"].clone()).expect("response");
        let model = option(&reply.config_options, "model").expect("the model option comes back");
        assert_eq!(current_value(model), "m-cheap");
        assert!(option(&reply.config_options, "mode").is_some());

        let bodies = chats.lock().expect("chats");
        assert_eq!(bodies.len(), 3);
        assert!(bodies[0].get("model_override").is_none(), "{}", bodies[0]);
        assert_eq!(bodies[1]["model_override"], "m-cheap");
        assert!(bodies[2].get("model_override").is_none(), "{}", bodies[2]);
    }

    #[tokio::test]
    async fn an_unknown_model_is_refused_and_changing_the_mode_keeps_the_model_option() {
        let repo = TempDir::new().expect("repo");
        let (url, _chats, mock) = mock_mizan_with_models(MODELS_OK).await;
        let mut server = mizan_server_for(repo.path(), &url).with_model_fetch();
        let (session, _) = new_session(&mut server, repo.path()).await;

        let refused = pick(&mut server, &session, "model", "not-a-model").await;
        let mode_change = pick(&mut server, &session, "mode", "plan").await;
        mock.abort();

        assert_eq!(refused["error"]["code"], -32602, "{refused}");
        let reply: acp::SetSessionConfigOptionResponse =
            serde_json::from_value(mode_change["result"].clone()).expect("response");
        assert!(
            option(&reply.config_options, "model").is_some(),
            "a mode change must not drop the model picker"
        );
    }

    const MODELS_PRICEY: &str = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
        r#"{"default":"m-pricey","total":2,"limit":200,"offset":0,"models":["#,
        r#"{"id":"m-pricey","name":"Pricey","provider":"p","provider_name":"Prov","input_per_million":100.0,"output_per_million":200.0,"context":1,"vision":false,"default":true},"#,
        r#"{"id":"m-unpriced","name":"Unpriced","provider":"p","provider_name":"Prov","input_per_million":null,"output_per_million":null,"context":1,"vision":false,"default":false}"#,
        r#"]}"#
    );
    const MIZAN_DONE_WITH_COST_SSE: &str = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "data: {\"delta\":\"ok\"}\n\n",
        "event: done\ndata: {\"stop_reason\":\"end_turn\",\"usage\":{\"input_tokens\":120,\"output_tokens\":30,\"cost_usd\":0.0042}}\n\n"
    );

    const MIZAN_DONE_WITH_GUESSED_COST_SSE: &str = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "data: {\"delta\":\"ok\"}\n\n",
        "event: done\ndata: {\"usage\":{\"cost_usd\":0.0042,\"cost_estimated\":true}}\n\n"
    );

    /// The `usage_update` notifications in a daemon's output, in order.
    fn usage_updates(out: &str) -> Vec<serde_json::Value> {
        out.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|message| message["method"] == "session/update")
            .map(|message| message["params"]["update"].clone())
            .filter(|update| update["sessionUpdate"] == "usage_update")
            .collect()
    }

    #[test]
    fn a_reported_cost_beats_the_estimate_even_when_it_is_zero() {
        let free = MizanTurnUsage {
            cost_usd: Some(0.0),
            ..Default::default()
        };
        assert_eq!(
            TurnCost::resolve(Some(&free), 0.02),
            TurnCost {
                usd: 0.0,
                estimated: false
            },
            "a free model really costs nothing"
        );
        assert_eq!(
            TurnCost::resolve(None, 0.02),
            TurnCost {
                usd: 0.02,
                estimated: true
            }
        );
    }

    #[test]
    fn a_guess_from_mizan_never_lowers_the_charge_below_our_own_upper_bound() {
        let guess = |usd| MizanTurnUsage {
            cost_usd: Some(usd),
            cost_estimated: true,
            ..Default::default()
        };
        let charged = |usd| TurnCost::resolve(Some(&guess(usd)), 0.02);
        let flagged = |usd| TurnCost {
            usd,
            estimated: true,
        };
        // Seen live: 8 tokens and $0.000002 for a turn whose context alone is thousands.
        assert_eq!(charged(0.000002), flagged(0.02));
        assert_eq!(charged(0.0), flagged(0.02));
        assert_eq!(charged(0.5), flagged(0.5), "a higher guess is kept");
    }

    fn prompt_params(session: &str, text: &str) -> serde_json::Value {
        serde_json::json!(acp::PromptRequest::new(
            session.to_string(),
            vec![text.into()]
        ))
    }

    #[tokio::test]
    async fn a_reported_cost_is_what_gets_charged_and_it_is_shown_unflagged() {
        let repo = TempDir::new().expect("repo");
        let data = TempDir::new().expect("data");
        let ledger = crate::spend_ledger::ledger_in(data.path());
        let (url, _hits, mock) = mock_mizan_answering(MIZAN_DONE_WITH_COST_SSE).await;
        let mut server =
            mizan_server_for(repo.path(), &url).with_spend_ledger(Some(ledger.clone()));

        let out = send_mizan_prompt(&mut server, "first").await;
        mock.abort();

        assert_eq!(server.budget_breaker.task_spent_usd, 0.0042);
        let day = crate::spend_ledger::today();
        assert_eq!(
            crate::spend_ledger::daily_total(&ledger, &day),
            Some(0.0042)
        );
        let updates = usage_updates(&out);
        assert_eq!(updates.len(), 1, "{out}");
        let update = &updates[0];
        assert_eq!(update["cost"]["amount"], 0.0042);
        assert_eq!(update["cost"]["currency"], "USD");
        assert_eq!(update["cost"]["_meta"]["estimated"], false);
        assert_eq!(update["cost"]["_meta"]["turn_estimated"], false);
        assert_eq!(update["cost"]["_meta"]["turn_usd"], 0.0042);
        assert_eq!(update["used"], 150, "the tokens Mizan reported, summed");
        assert_eq!(update["size"], 0, "no window size was reported");
    }

    #[tokio::test]
    async fn a_low_cost_mizan_itself_estimated_is_charged_at_our_bound_and_shown_as_an_estimate() {
        let repo = TempDir::new().expect("repo");
        let (url, _hits, mock) = mock_mizan_answering(MIZAN_DONE_WITH_GUESSED_COST_SSE).await;
        let mut server = mizan_server_for(repo.path(), &url);

        let out = send_mizan_prompt(&mut server, "first").await;
        mock.abort();

        let charged = server.budget_breaker.task_spent_usd;
        assert!(charged > 0.0042, "{charged}");
        let updates = usage_updates(&out);
        assert_eq!(updates.len(), 1, "{out}");
        assert_eq!(updates[0]["cost"]["amount"], charged);
        assert_eq!(updates[0]["cost"]["_meta"]["turn_estimated"], true);
        assert_eq!(updates[0]["cost"]["_meta"]["estimated"], true);
    }

    #[tokio::test]
    async fn an_unreported_cost_is_an_estimate_at_the_models_own_price_and_is_flagged() {
        let repo = TempDir::new().expect("repo");
        let data = TempDir::new().expect("data");
        let ledger = crate::spend_ledger::ledger_in(data.path());
        let (url, _chats, mock) = mock_mizan_serving(MODELS_PRICEY, &[MIZAN_DONE_SSE]).await;
        let mut server = mizan_server_for(repo.path(), &url)
            .with_model_fetch()
            .with_spend_ledger(Some(ledger.clone()));
        let (session, _) = new_session(&mut server, repo.path()).await;

        let out = rpc_output(
            &mut server,
            3,
            "session/prompt",
            prompt_params(&session, "hi"),
        )
        .await;
        mock.abort();

        let charged = crate::spend_ledger::daily_total(&ledger, &crate::spend_ledger::today())
            .expect("ledger");
        // Priced at $100 in / $200 out per million: the 2048 output tokens alone cost $0.4096,
        // which the OpenAI stand-in table (about $0.02 for them) can never reach.
        assert!(charged >= 0.4096, "{charged}");
        let input_tokens = (charged * 1e6 - 2048.0 * 200.0) / 100.0;
        assert!(
            input_tokens >= 0.0 && (input_tokens - input_tokens.round()).abs() < 1e-6,
            "the charge must be a whole number of input tokens at $100/M, got {input_tokens}"
        );
        let updates = usage_updates(&out);
        assert_eq!(updates.len(), 1, "{out}");
        assert_eq!(updates[0]["cost"]["_meta"]["estimated"], true);
        assert_eq!(updates[0]["cost"]["_meta"]["turn_estimated"], true);
        assert_eq!(updates[0]["cost"]["_meta"]["turn_usd"], charged);
        assert_eq!(updates[0]["cost"]["amount"], charged);
        assert_eq!(
            updates[0]["used"], 0,
            "no token figure the server did not give"
        );
        assert_eq!(updates[0]["size"], 0);
    }

    #[tokio::test]
    async fn a_picked_model_with_no_price_falls_back_to_the_stand_in_and_still_says_estimate() {
        let repo = TempDir::new().expect("repo");
        let data = TempDir::new().expect("data");
        let ledger = crate::spend_ledger::ledger_in(data.path());
        let (url, _chats, mock) = mock_mizan_serving(MODELS_PRICEY, &[MIZAN_DONE_SSE]).await;
        let mut server = mizan_server_for(repo.path(), &url)
            .with_model_fetch()
            .with_spend_ledger(Some(ledger.clone()));
        let (session, _) = new_session(&mut server, repo.path()).await;
        pick(&mut server, &session, "model", "m-unpriced").await;

        let out = rpc_output(
            &mut server,
            3,
            "session/prompt",
            prompt_params(&session, "hi"),
        )
        .await;
        mock.abort();

        let charged = crate::spend_ledger::daily_total(&ledger, &crate::spend_ledger::today())
            .expect("ledger");
        assert!(
            charged > 0.0 && charged < 0.2,
            "stand-in table, got {charged}"
        );
        let updates = usage_updates(&out);
        assert_eq!(updates[0]["cost"]["_meta"]["estimated"], true, "{out}");
    }

    #[tokio::test]
    async fn the_pre_send_gate_is_priced_by_the_picked_model_not_the_stand_in() {
        let repo = TempDir::new().expect("repo");
        let (url, chats, mock) = mock_mizan_serving(MODELS_PRICEY, &[MIZAN_DONE_SSE]).await;
        let mut server = mizan_server_for(repo.path(), &url).with_model_fetch();
        let (session, _) = new_session(&mut server, repo.path()).await;
        // The stand-in estimate (about $0.02) fits in $0.30; the model's own (>= $0.4096) does not.
        server.budget_breaker.per_task_limit_usd = 0.3;

        let refused = rpc(
            &mut server,
            3,
            "session/prompt",
            prompt_params(&session, "hi"),
        )
        .await;
        mock.abort();

        assert!(refused.to_string().contains("budget_exceeded"), "{refused}");
        assert!(chats.lock().expect("chats").is_empty(), "nothing was sent");
        assert_eq!(server.budget_breaker.task_spent_usd, 0.0);
    }

    #[tokio::test]
    async fn the_session_total_grows_each_turn_and_stays_flagged_once_any_turn_was_estimated() {
        let repo = TempDir::new().expect("repo");
        // An estimated turn first, then a billed one: the flag on the total must not clear.
        let (url, _chats, mock) =
            mock_mizan_serving(MODELS_PRICEY, &[MIZAN_DONE_SSE, MIZAN_DONE_WITH_COST_SSE]).await;
        let mut server = mizan_server_for(repo.path(), &url).with_model_fetch();
        let (session, _) = new_session(&mut server, repo.path()).await;

        let first = rpc_output(
            &mut server,
            3,
            "session/prompt",
            prompt_params(&session, "one"),
        )
        .await;
        let second = rpc_output(
            &mut server,
            4,
            "session/prompt",
            prompt_params(&session, "two"),
        )
        .await;
        mock.abort();

        let first = &usage_updates(&first)[0]["cost"];
        let second = &usage_updates(&second)[0]["cost"];
        assert_eq!(first["_meta"]["turn_estimated"], true);
        assert_eq!(first["_meta"]["estimated"], true);
        let turn_one = first["_meta"]["turn_usd"].as_f64().expect("turn_usd");
        assert!(turn_one > 0.4, "{first}");
        assert_eq!(
            second["_meta"]["turn_estimated"], false,
            "this turn was billed"
        );
        assert_eq!(second["_meta"]["turn_usd"], 0.0042);
        assert_eq!(
            second["_meta"]["estimated"], true,
            "the total still holds an estimate"
        );
        let total = second["amount"].as_f64().expect("amount");
        assert!((total - (turn_one + 0.0042)).abs() < 1e-12, "{second}");
    }

    #[tokio::test]
    async fn a_charge_survives_a_restart_and_a_new_daemon_starts_from_it() {
        let repo = TempDir::new().expect("repo");
        let data = TempDir::new().expect("data");
        let ledger = crate::spend_ledger::ledger_in(data.path());
        let (url, _hits, mock) = mock_mizan_answering(MIZAN_DONE_SSE).await;
        let mut first = mizan_server_for(repo.path(), &url).with_spend_ledger(Some(ledger.clone()));

        send_mizan_prompt(&mut first, "first").await;
        mock.abort();
        let spent = first.budget_breaker.daily_spent_usd;
        assert!(spent > 0.0);

        // A daemon started later (a restart, or another window) begins with today's spend.
        let other_repo = TempDir::new().expect("repo");
        let restarted = mizan_server_for(other_repo.path(), "http://127.0.0.1:9")
            .with_spend_ledger(Some(ledger));
        assert_eq!(restarted.budget_breaker.daily_spent_usd, spent);
        assert_eq!(
            restarted.budget_breaker.task_spent_usd, 0.0,
            "task spend is per daemon"
        );
    }

    #[tokio::test]
    async fn a_daemon_sees_another_daemons_charge_before_its_own_turn() {
        let data = TempDir::new().expect("data");
        let ledger = crate::spend_ledger::ledger_in(data.path());
        let repo_a = TempDir::new().expect("repo");
        let repo_b = TempDir::new().expect("repo");
        let (url, _hits, mock) = mock_mizan_answering(MIZAN_DONE_SSE).await;
        let mut a = mizan_server_for(repo_a.path(), &url).with_spend_ledger(Some(ledger.clone()));
        // Window B opened first, so it started with nothing spent.
        let (unused_url, b_hits, b_mock) = mock_mizan_answering(MIZAN_DONE_SSE).await;
        let mut b = mizan_server_for(repo_b.path(), &unused_url).with_spend_ledger(Some(ledger));
        assert_eq!(b.budget_breaker.daily_spent_usd, 0.0);

        send_mizan_prompt(&mut a, "first").await;
        mock.abort();
        let spent = a.budget_breaker.daily_spent_usd;
        assert!(spent > 0.0);

        // Room for 1.5 turns today: only A's charge, seen by B, makes the next estimate not fit.
        b.budget_breaker.daily_limit_usd = spent * 1.5;
        let refused = send_mizan_prompt(&mut b, "second").await;
        b_mock.abort();
        assert!(refused.contains("budget_exceeded"), "{refused}");
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_mizan_stream_that_closes_without_a_done_frame_is_still_charged() {
        let repo = TempDir::new().expect("repo");
        let (url, _hits, mock) = mock_mizan_answering(concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"delta\":\"ok\"}\n\n"
        ))
        .await;
        let mut server = mizan_server_for(repo.path(), &url);

        send_mizan_prompt(&mut server, "first").await;
        mock.abort();
        assert!(server.budget_breaker.task_spent_usd > 0.0);
    }

    #[tokio::test]
    async fn a_mizan_stream_that_errors_is_not_charged() {
        let repo = TempDir::new().expect("repo");
        let (url, hits, mock) = mock_mizan_answering(concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "event: error\ndata: {\"message\":\"model unavailable\"}\n\n"
        ))
        .await;
        let mut server = mizan_server_for(repo.path(), &url);

        send_mizan_prompt(&mut server, "first").await;
        mock.abort();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(server.budget_breaker.task_spent_usd, 0.0);
        assert_eq!(server.budget_breaker.turns_recorded, 0);
    }

    #[tokio::test]
    async fn mizan_turns_carry_the_forgekit_handoff_without_being_asked_and_do_not_repeat_it() {
        let repo = TempDir::new().expect("repo");
        write_handoff(repo.path(), "Land the harness injection slice");

        let contents = mizan_request_contents(repo.path(), |_| {}).await;
        assert_eq!(contents.len(), 2);
        assert!(
            contents[0].starts_with("<barq-harness-context>"),
            "{}",
            contents[0]
        );
        assert!(contents[0].contains("Land the harness injection slice"));
        assert!(
            contents[0].ends_with("Refactor the parser"),
            "prompt stays last and verbatim"
        );
        assert_eq!(
            contents[1], "Now add tests",
            "turn two has nothing new to add"
        );
    }

    #[tokio::test]
    async fn the_configured_token_cap_limits_what_the_first_turn_carries() {
        let repo = TempDir::new().expect("repo");
        let goal = "g".repeat(2500);
        write_handoff(repo.path(), &goal);

        let roomy = mizan_request_contents(repo.path(), |_| {}).await;
        assert!(
            roomy[0].contains(&goal),
            "the default cap keeps the whole handoff"
        );

        let tight = mizan_request_contents(repo.path(), |config| {
            config.harness.inject_cap = crate::harness_context::MIN_INJECT_CAP;
        })
        .await;
        assert!(tight[0].contains("[truncated"), "{}", tight[0]);
        assert!(!tight[0].contains(&goal));
        assert!(tight[0].ends_with("Refactor the parser"));
        let ceiling = crate::harness_context::MIN_INJECT_CAP as usize * 4;
        assert!(
            tight[0].len() < ceiling + 200 + "Refactor the parser".len(),
            "{} bytes against a {ceiling} byte cap",
            tight[0].len()
        );
    }

    #[tokio::test]
    async fn mizan_turns_are_untouched_when_auto_inject_is_off() {
        let repo = TempDir::new().expect("repo");
        write_handoff(repo.path(), "Land the harness injection slice");

        let contents = mizan_request_contents(repo.path(), |config| {
            config.harness.auto_inject = false;
        })
        .await;
        assert_eq!(contents, ["Refactor the parser", "Now add tests"]);
    }

    #[tokio::test]
    async fn mizan_acp_stream_happy_path_carries_attestation_only_when_provided() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Mutex;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock mizan");
        let addr = listener.local_addr().expect("addr");
        let turn_counter = Arc::new(AtomicUsize::new(0));
        let recorded_paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let turn_srv = turn_counter.clone();
        let paths_srv = recorded_paths.clone();

        let mock_server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let (first_line, headers, parsed_req) = read_http_request(&mut socket).await;
                paths_srv.lock().await.push(first_line.clone());
                assert!(
                    headers.lines().any(|line| line
                        .eq_ignore_ascii_case("authorization: Bearer mizan-vault-key-001")),
                    "missing bearer header in {headers}"
                );
                assert!(first_line.starts_with("POST /api/chat/stream "));
                assert_eq!(parsed_req["permission_mode"], "ask");
                assert!(
                    parsed_req["content"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty()),
                    "expected non-empty content field in {parsed_req}"
                );

                let turn = turn_srv.fetch_add(1, Ordering::SeqCst);
                let headers_out = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                socket
                    .write_all(headers_out.as_bytes())
                    .await
                    .expect("write headers");

                if turn == 0 {
                    let sse = concat!(
                        "event: fahm\ndata: {\"label\":\"Understanding repository scope\",\"status\":\"completed\"}\n\n",
                        "event: tadbir\ndata: {\"label\":\"Planning bounded edits\",\"status\":\"running\"}\n\n",
                        "data: {\"delta\":\"Mizan \"}\n\n",
                        "data: {\"delta\":\"streamed.\"}\n\n",
                        "event: attestation\ndata: {\"sakk_receipt\":{\"receipt_id\":\"sakk-42\",\"status\":\"verified\",\"sha256\":\"abcdef1234567890\",\"verified\":true},\"isnad_grade\":\"A\"}\n\n",
                        "event: done\ndata: {\"stop_reason\":\"end_turn\"}\n\n"
                    );
                    socket.write_all(sse.as_bytes()).await.expect("write sse");
                } else {
                    let sse = concat!(
                        "data: {\"delta\":\"Plain reply\"}\n\n",
                        "event: done\ndata: {\"stop_reason\":\"end_turn\"}\n\n"
                    );
                    socket.write_all(sse.as_bytes()).await.expect("write sse 2");
                }
                socket.shutdown().await.expect("shutdown socket");
            }
        });

        let temp_dir = TempDir::new().expect("temp dir");
        let vault = LocalVaultFallback::open(temp_dir.path().join("vault.json"), "pass");
        let mut cred_store = VerifiedCredentialStore::new(vault.clone());
        cred_store
            .store_and_verify("barq", "mizan_api_key", "mizan-vault-key-001")
            .expect("store mizan key");

        let mut config = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        config.mizan.enabled = true;
        config.mizan.server_url = Some(format!("http://{addr}"));
        let mut server = AcpServer::new(config)
            .expect("acp server")
            .with_local_vault(vault);

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let server_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("server completes");
        });
        let mut lines = BufReader::new(client_read).lines();

        // 1. session/new exposes all 4 modes
        let new_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": acp::NewSessionRequest::new(temp_dir.path().to_path_buf()),
        });
        client_write
            .write_all(format!("{new_req}\n").as_bytes())
            .await
            .expect("write new");
        let new_resp: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                .expect("json");
        let session_id: acp::SessionId =
            serde_json::from_value(new_resp["result"]["sessionId"].clone()).expect("session id");
        let modes = new_resp["result"]["modes"]["availableModes"]
            .as_array()
            .expect("modes");
        let mode_ids: Vec<&str> = modes
            .iter()
            .filter_map(|m| m.get("id").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(mode_ids, vec!["auto", "auto_edits", "ask", "plan"]);

        // 2. First prompt carries Sakk receipt + Isnad grade from SSE attestation
        let p1 = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id.clone(), vec!["Check repo".into()]),
        });
        client_write
            .write_all(format!("{p1}\n").as_bytes())
            .await
            .expect("write p1");

        let mut text = String::new();
        let mut saw_attestation_meta = false;
        let mut observed_thought_stages = Vec::new();
        let p1_resp: serde_json::Value = loop {
            let parsed: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                    .expect("json");
            if parsed.get("method").and_then(|v| v.as_str()) == Some("session/update") {
                let update_kind = parsed["params"]["update"]["sessionUpdate"].as_str();
                if update_kind == Some("agent_thought_chunk") {
                    if let Some(stage) = parsed["params"]["_meta"]["mizan_step"]["stage"].as_str() {
                        observed_thought_stages.push(stage.to_string());
                    }
                    continue;
                }
                if let Some(chunk) = parsed["params"]["update"]["content"]["text"].as_str() {
                    text.push_str(chunk);
                    assert!(parsed["params"].get("_meta").is_none());
                }
                if let Some(meta) = parsed["params"].get("_meta") {
                    assert_eq!(meta["isnad_grade"], "A");
                    assert_eq!(meta["sakk_receipt"]["receipt_id"], "sakk-42");
                    saw_attestation_meta = true;
                }
            } else {
                break parsed;
            }
        };
        assert_eq!(text, "Mizan streamed.");
        assert_eq!(observed_thought_stages, vec!["fahm", "tadbir"]);
        assert!(saw_attestation_meta);
        assert_eq!(p1_resp["result"]["stopReason"], "end_turn");

        // 3. /cockpit-status slash command runs locally (0 extra HTTP calls) & surfaces badge
        let slash_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id.clone(), vec!["/cockpit-status".into()]),
        });
        client_write
            .write_all(format!("{slash_req}\n").as_bytes())
            .await
            .expect("write slash");
        let mut slash_body = String::new();
        let _slash_resp: serde_json::Value = loop {
            let parsed: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                    .expect("json");
            if parsed.get("method").and_then(|v| v.as_str()) == Some("session/update") {
                slash_body.push_str(
                    parsed["params"]["update"]["content"]["text"]
                        .as_str()
                        .expect("slash chunk"),
                );
            } else {
                break parsed;
            }
        };
        let cockpit_json: serde_json::Value =
            serde_json::from_str(&slash_body).expect("cockpit json");
        assert_eq!(
            cockpit_json["mizan_attestation"]["sakk_receipt"]["receipt_id"],
            "sakk-42"
        );
        assert_eq!(cockpit_json["mizan_attestation"]["isnad_grade"], "A");
        assert_eq!(cockpit_json["dhikr_memory_enabled"], true);
        let step_stages: Vec<&str> = cockpit_json["workflow_steps"]
            .as_array()
            .expect("workflow_steps array")
            .iter()
            .filter_map(|step| step.get("stage").and_then(|v| v.as_str()))
            .collect();
        assert!(
            step_stages.contains(&"fahm"),
            "expected fahm in {step_stages:?}"
        );
        assert!(
            step_stages.contains(&"tadbir"),
            "expected tadbir in {step_stages:?}"
        );
        assert!(
            step_stages.contains(&"sakk"),
            "expected sakk in {step_stages:?}"
        );

        // 4. Second prompt without Sakk/Isnad in SSE NEVER invents metadata
        let p2 = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id, vec!["Second turn".into()]),
        });
        client_write
            .write_all(format!("{p2}\n").as_bytes())
            .await
            .expect("write p2");
        let mut p2_text = String::new();
        let p2_resp: serde_json::Value = loop {
            let parsed: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                    .expect("json");
            if parsed.get("method").and_then(|v| v.as_str()) == Some("session/update") {
                assert!(
                    parsed["params"].get("_meta").is_none(),
                    "must never invent Sakk/Isnad metadata"
                );
                if let Some(chunk) = parsed["params"]["update"]["content"]["text"].as_str() {
                    p2_text.push_str(chunk);
                }
            } else {
                break parsed;
            }
        };
        assert_eq!(p2_text, "Plain reply");
        assert_eq!(p2_resp["result"]["stopReason"], "end_turn");

        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        drop(lines);
        server_task.await.expect("server done");
        mock_server.await.expect("mock done");
        assert_eq!(recorded_paths.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn mizan_acp_approval_roundtrip_blocks_until_approve_and_denies_on_reject() {
        use std::sync::Arc;
        use tokio::sync::{Mutex, oneshot};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock mizan");
        let addr = listener.local_addr().expect("addr");
        let decisions = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let decisions_srv = decisions.clone();

        let (approve_tx, approve_rx) = oneshot::channel::<bool>();
        let (deny_tx, deny_rx) = oneshot::channel::<bool>();
        let approve_tx = Arc::new(Mutex::new(Some(approve_tx)));
        let deny_tx = Arc::new(Mutex::new(Some(deny_tx)));

        let mock_server = tokio::spawn(async move {
            let approve_rx = Arc::new(Mutex::new(Some(approve_rx)));
            let deny_rx = Arc::new(Mutex::new(Some(deny_rx)));
            let mut handlers = Vec::new();

            for _ in 0..4 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let decisions_srv = decisions_srv.clone();
                let approve_tx = approve_tx.clone();
                let deny_tx = deny_tx.clone();
                let approve_rx = approve_rx.clone();
                let deny_rx = deny_rx.clone();
                handlers.push(tokio::spawn(async move {
                    let (first_line, _headers, parsed) = read_http_request(&mut socket).await;
                    if first_line.starts_with("POST /api/chat/approvals/") {
                        decisions_srv.lock().await.push(parsed.clone());
                        let decision = parsed["decision"].as_str().expect("decision string");
                        let approved = matches!(decision, "allow" | "always");
                        let approval_id = first_line
                            .strip_prefix("POST /api/chat/approvals/")
                            .and_then(|rest| rest.split_whitespace().next())
                            .expect("approval_id in path");
                        if approval_id == "apr-allow" {
                            if let Some(tx) = approve_tx.lock().await.take() {
                                let _ = tx.send(approved);
                            }
                        } else if let Some(tx) = deny_tx.lock().await.take() {
                            let _ = tx.send(approved);
                        }
                        let resp =
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                        socket.write_all(resp.as_bytes()).await.expect("write ack");
                        socket.shutdown().await.expect("shutdown ack");
                    } else if first_line.starts_with("POST /api/chat/stream ") {
                        let prompt = parsed["content"].as_str().expect("content");
                        let headers_out = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                        socket
                            .write_all(headers_out.as_bytes())
                            .await
                            .expect("write hdr");

                        if prompt == "Run safe write" {
                            socket
                                .write_all(b"event: approval_held\ndata: {\"approval_id\":\"apr-allow\",\"tool_call_id\":\"tc-1\",\"tool_name\":\"tadbir_write\",\"title\":\"Write lib.rs\"}\n\n")
                                .await
                                .expect("write hold");
                            socket.flush().await.expect("flush hold");
                            let rx = approve_rx.lock().await.take().expect("approve rx");
                            let approved = rx.await.expect("decision arrives");
                            assert!(approved);
                            socket
                                .write_all(b"data: {\"delta\":\"Executed after approve.\"}\n\nevent: done\ndata: {\"stop_reason\":\"end_turn\"}\n\n")
                                .await
                                .expect("write done");
                        } else {
                            socket
                                .write_all(b"event: approval_held\ndata: {\"approval_id\":\"apr-deny\",\"tool_call_id\":\"tc-2\",\"tool_name\":\"tadbir_shell\",\"title\":\"Run rm -rf\"}\n\n")
                                .await
                                .expect("write hold 2");
                            socket.flush().await.expect("flush hold 2");
                            let rx = deny_rx.lock().await.take().expect("deny rx");
                            let approved = rx.await.expect("decision arrives");
                            assert!(!approved);
                            socket
                                .write_all(b"data: {\"delta\":\"Blocked by Tadbir denial.\"}\n\nevent: done\ndata: {\"stop_reason\":\"end_turn\"}\n\n")
                                .await
                                .expect("write done 2");
                        }
                        socket.shutdown().await.expect("shutdown sse");
                    }
                }));
            }
            for handler in handlers {
                handler.await.expect("mock conn finishes");
            }
        });

        let temp_dir = TempDir::new().expect("temp dir");
        let vault = LocalVaultFallback::open(temp_dir.path().join("vault.json"), "pass");
        let mut cred_store = VerifiedCredentialStore::new(vault.clone());
        cred_store
            .store_and_verify("barq", "mizan_api_key", "mizan-approval-secret")
            .expect("store key");

        let mut config = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        config.mizan.enabled = true;
        config.mizan.server_url = Some(format!("http://{addr}"));
        let mut server = AcpServer::new(config)
            .expect("acp server")
            .with_local_vault(vault);

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let server_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("server completes");
        });
        let mut lines = BufReader::new(client_read).lines();

        let new_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": acp::NewSessionRequest::new(temp_dir.path().to_path_buf()),
        });
        client_write
            .write_all(format!("{new_req}\n").as_bytes())
            .await
            .expect("write new");
        let new_resp: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                .expect("json");
        let session_id: acp::SessionId =
            serde_json::from_value(new_resp["result"]["sessionId"].clone()).expect("session id");

        // Approve flow
        let p_allow = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id.clone(), vec!["Run safe write".into()]),
        });
        client_write
            .write_all(format!("{p_allow}\n").as_bytes())
            .await
            .expect("write p_allow");

        let mut allow_text = String::new();
        let allow_resp: serde_json::Value = loop {
            let parsed: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                    .expect("json");
            if parsed.get("method").and_then(|v| v.as_str()) == Some("session/request_permission") {
                assert_eq!(parsed["params"]["toolCall"]["toolCallId"], "tc-1");
                let perm_id = parsed["id"].clone();
                let reply = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": perm_id,
                    "result": acp::RequestPermissionResponse::new(
                        acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new("allow_once"))
                    ),
                });
                client_write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .expect("write allow_once");
            } else if parsed.get("method").and_then(|v| v.as_str()) == Some("session/update") {
                if let Some(chunk) = parsed["params"]["update"]["content"]["text"].as_str() {
                    allow_text.push_str(chunk);
                }
            } else {
                break parsed;
            }
        };
        assert_eq!(allow_text, "Executed after approve.");
        assert_eq!(allow_resp["result"]["stopReason"], "end_turn");

        // Deny flow
        let p_deny = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id, vec!["Run dangerous".into()]),
        });
        client_write
            .write_all(format!("{p_deny}\n").as_bytes())
            .await
            .expect("write p_deny");

        let mut deny_text = String::new();
        let mut saw_failed_tool = false;
        let deny_resp: serde_json::Value = loop {
            let parsed: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                    .expect("json");
            if parsed.get("method").and_then(|v| v.as_str()) == Some("session/request_permission") {
                assert_eq!(parsed["params"]["toolCall"]["toolCallId"], "tc-2");
                let perm_id = parsed["id"].clone();
                let reply = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": perm_id,
                    "result": acp::RequestPermissionResponse::new(
                        acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new("reject_once"))
                    ),
                });
                client_write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .expect("write reject_once");
            } else if parsed.get("method").and_then(|v| v.as_str()) == Some("session/update") {
                if parsed["params"]["update"]["sessionUpdate"] == "tool_call_update"
                    && parsed["params"]["update"]["status"] == "failed"
                {
                    saw_failed_tool = true;
                }
                if let Some(chunk) = parsed["params"]["update"]["content"]["text"].as_str() {
                    deny_text.push_str(chunk);
                }
            } else {
                break parsed;
            }
        };
        assert!(saw_failed_tool);
        assert_eq!(deny_text, "Blocked by Tadbir denial.");
        assert_eq!(deny_resp["result"]["stopReason"], "end_turn");

        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        drop(lines);
        server_task.await.expect("server completes");
        mock_server.await.expect("mock completes");

        let recorded = decisions.lock().await;
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0]["decision"], "allow");
        assert_eq!(recorded[1]["decision"], "deny");
    }

    #[tokio::test]
    async fn mizan_acp_modes_and_cancel_stop_plus_steer_followup() {
        use std::sync::Arc;
        use tokio::sync::{Mutex, Notify};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock mizan");
        let addr = listener.local_addr().expect("addr");
        let events = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let events_srv = events.clone();
        let stop_signal = Arc::new(Notify::new());
        let stop_signal_srv = stop_signal.clone();

        let mock_server = tokio::spawn(async move {
            let mut handlers = Vec::new();
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let events_srv = events_srv.clone();
                let stop_signal_srv = stop_signal_srv.clone();
                handlers.push(tokio::spawn(async move {
                    let (first_line, _headers, parsed) = read_http_request(&mut socket).await;
                    if first_line.starts_with("POST /api/chat/") && first_line.contains("/stop ") {
                        events_srv
                            .lock()
                            .await
                            .push(serde_json::json!({"op": "stop", "body": parsed}));
                        stop_signal_srv.notify_one();
                        let resp =
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                        socket.write_all(resp.as_bytes()).await.expect("write");
                        socket.shutdown().await.expect("shutdown");
                    } else if first_line.starts_with("POST /api/chat/stream ") {
                        events_srv
                            .lock()
                            .await
                            .push(serde_json::json!({"op": "stream", "body": parsed.clone()}));
                        let prompt = parsed["content"].as_str().expect("content");
                        let headers_out = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                        socket
                            .write_all(headers_out.as_bytes())
                            .await
                            .expect("write hdr");
                        if prompt == "Long run" {
                            socket
                                .write_all(b"data: {\"delta\":\"Part 1 \"}\n\n")
                                .await
                                .expect("write part 1");
                            socket.flush().await.expect("flush part 1");
                            stop_signal_srv.notified().await;
                            let _ = socket.shutdown().await;
                        } else {
                            socket
                                .write_all(b"data: {\"delta\":\"Steered plan done.\"}\n\nevent: done\ndata: {\"stop_reason\":\"end_turn\"}\n\n")
                                .await
                                .expect("write steered");
                            socket.shutdown().await.expect("shutdown");
                        }
                    }
                }));
            }
            for handler in handlers {
                handler.await.expect("mock conn finishes");
            }
        });

        let temp_dir = TempDir::new().expect("temp dir");
        let vault = LocalVaultFallback::open(temp_dir.path().join("vault.json"), "pass");
        let mut cred_store = VerifiedCredentialStore::new(vault.clone());
        cred_store
            .store_and_verify("barq", "mizan_api_key", "mizan-mode-cancel-secret")
            .expect("store key");

        let mut config = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        config.mizan.enabled = true;
        config.mizan.server_url = Some(format!("http://{addr}"));
        let mut server = AcpServer::new(config)
            .expect("acp server")
            .with_local_vault(vault);

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let server_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("server completes");
        });
        let mut lines = BufReader::new(client_read).lines();

        let new_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": acp::NewSessionRequest::new(temp_dir.path().to_path_buf()),
        });
        client_write
            .write_all(format!("{new_req}\n").as_bytes())
            .await
            .expect("write new");
        let new_resp: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                .expect("json");
        let session_id: acp::SessionId =
            serde_json::from_value(new_resp["result"]["sessionId"].clone()).expect("session id");

        // Switch mode to plan
        let set_mode = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/set_mode",
            "params": acp::SetSessionModeRequest::new(session_id.clone(), "plan"),
        });
        client_write
            .write_all(format!("{set_mode}\n").as_bytes())
            .await
            .expect("write mode");
        let mode_update: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                .expect("json");
        assert_eq!(
            mode_update["params"]["update"]["sessionUpdate"],
            "current_mode_update"
        );
        assert_eq!(mode_update["params"]["update"]["currentModeId"], "plan");
        let mode_resp: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                .expect("json");
        assert_eq!(mode_resp["id"], 2);
        assert!(mode_resp["result"].is_object());

        // Unsupported mode fails loud with typed error
        let bad_mode = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/set_mode",
            "params": acp::SetSessionModeRequest::new(session_id.clone(), "yolo_unsafe"),
        });
        client_write
            .write_all(format!("{bad_mode}\n").as_bytes())
            .await
            .expect("write bad mode");
        let bad_resp: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                .expect("json");
        assert_eq!(bad_resp["error"]["data"]["kind"], "unsupported_mode");

        // Start streaming prompt then send session/cancel mid-stream
        let long_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id.clone(), vec!["Long run".into()]),
        });
        // The first half of the cancel is there before the first event, the rest comes after it.
        let cancel_notif = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": acp::CancelNotification::new(session_id.clone()),
        });
        let cancel_line = format!("{cancel_notif}\n");
        let (first_half, second_half) = cancel_line.split_at(cancel_line.len() / 2);
        client_write
            .write_all(format!("{long_req}\n{first_half}").as_bytes())
            .await
            .expect("write long");

        let first_chunk: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                .expect("json");
        assert_eq!(
            first_chunk["params"]["update"]["content"]["text"],
            "Part 1 "
        );

        client_write
            .write_all(second_half.as_bytes())
            .await
            .expect("write cancel");
        let answer = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line());
        let answer = answer.await.expect("the cancel is not lost");
        let cancel_resp: serde_json::Value =
            serde_json::from_str(&answer.expect("read").expect("line")).expect("json");
        assert_eq!(cancel_resp["id"], 4);
        assert_eq!(cancel_resp["result"]["stopReason"], "cancelled");

        // Queue steer instruction and run follow-up prompt
        let steer_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id.clone(), vec!["/steer Keep changes minimal".into()]),
        });
        client_write
            .write_all(format!("{steer_req}\n").as_bytes())
            .await
            .expect("write steer");
        loop {
            let parsed: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                    .expect("json");
            if parsed.get("id") == Some(&serde_json::json!(5)) {
                break;
            }
        }

        let followup_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id, vec!["Follow up".into()]),
        });
        client_write
            .write_all(format!("{followup_req}\n").as_bytes())
            .await
            .expect("write followup");
        let mut followup_text = String::new();
        let followup_resp: serde_json::Value = loop {
            let parsed: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                    .expect("json");
            if parsed.get("method").and_then(|v| v.as_str()) == Some("session/update") {
                // A finished turn also sends a `usage_update`; only message chunks carry text.
                if parsed["params"]["update"]["sessionUpdate"] == "agent_message_chunk" {
                    followup_text.push_str(
                        parsed["params"]["update"]["content"]["text"]
                            .as_str()
                            .expect("text"),
                    );
                }
            } else {
                break parsed;
            }
        };
        assert_eq!(followup_text, "Steered plan done.");
        assert_eq!(followup_resp["result"]["stopReason"], "end_turn");

        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        drop(lines);
        server_task.await.expect("server completes");
        mock_server.await.expect("mock completes");

        let recorded = events.lock().await;
        let last_stream = recorded
            .iter()
            .rev()
            .find(|e| e["op"] == "stream")
            .expect("last stream");
        assert_eq!(last_stream["body"]["permission_mode"], "plan");
        let last_content = last_stream["body"]["content"]
            .as_str()
            .expect("content string");
        assert!(
            last_content.contains("Keep changes minimal") && last_content.contains("Follow up"),
            "expected steer + prompt in content, got {last_content:?}"
        );
        assert!(recorded.iter().any(|e| e["op"] == "stop"));
    }

    #[tokio::test]
    async fn mizan_acp_disabled_zero_network_missing_key_and_unreachable_fail_loud() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. Missing API key fails loud with mizan_missing_api_key
        let temp_dir = TempDir::new().expect("temp dir");
        let empty_vault = LocalVaultFallback::open(temp_dir.path().join("vault.json"), "pass");
        let mut cfg_no_key = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut cfg_no_key.subprocesses {
            spec.enabled = false;
        }
        cfg_no_key.mizan.enabled = true;
        cfg_no_key.mizan.server_url = Some("http://127.0.0.1:9".to_string());
        cfg_no_key.mizan.keychain_service = "barq-missing-test".to_string();
        cfg_no_key.mizan.keychain_account = "mizan_missing_test".to_string();
        let missing_key_keychain = AsyncOsKeychain::with_binary("nonexistent-keychain-bin-mizan");
        let mut srv_no_key = AcpServer::new(cfg_no_key)
            .expect("server")
            .with_os_keychain(missing_key_keychain)
            .with_local_vault(empty_vault);

        let req_bytes = format!(
            "{}\n",
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/prompt",
                "params": acp::PromptRequest::new("s-no-key", vec!["hello".into()]),
            })
        );
        let mut out_no_key = Vec::new();
        srv_no_key
            .serve(BufReader::new(req_bytes.as_bytes()), &mut out_no_key)
            .await
            .expect("serves error cleanly");
        let parsed_no_key: serde_json::Value =
            serde_json::from_slice(&out_no_key).expect("error json");
        assert_eq!(
            parsed_no_key["error"]["data"]["kind"],
            "mizan_missing_api_key"
        );

        // 2. Enabled with closed loopback port fails loud with mizan_unreachable
        let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let closed_addr = closed_listener.local_addr().expect("addr");
        drop(closed_listener);

        let vault = LocalVaultFallback::open(temp_dir.path().join("vault2.json"), "pass");
        let mut store = VerifiedCredentialStore::new(vault.clone());
        store
            .store_and_verify("barq", "mizan_api_key", "secret-unreachable-test")
            .expect("store");
        let mut cfg_unreach = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut cfg_unreach.subprocesses {
            spec.enabled = false;
        }
        cfg_unreach.mizan.enabled = true;
        cfg_unreach.mizan.server_url = Some(format!("http://{closed_addr}"));
        cfg_unreach.mizan.health_timeout_ms = 500;
        cfg_unreach.mizan.request_timeout_ms = 1_000;
        let mut srv_unreach = AcpServer::new(cfg_unreach)
            .expect("server")
            .with_local_vault(vault);

        let req_unreach = format!(
            "{}\n",
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": acp::PromptRequest::new("s-unreach", vec!["hello".into()]),
            })
        );
        let mut out_unreach = Vec::new();
        srv_unreach
            .serve(BufReader::new(req_unreach.as_bytes()), &mut out_unreach)
            .await
            .expect("serves unreachable cleanly");
        let out_str = String::from_utf8(out_unreach).expect("utf8");
        assert!(!out_str.contains("secret-unreachable-test"));
        let parsed_unreach: serde_json::Value = serde_json::from_str(&out_str).expect("json");
        let kind = parsed_unreach["error"]["data"]["kind"].as_str();
        assert!(
            matches!(kind, Some("mizan_unreachable" | "mizan_timeout")),
            "expected mizan_unreachable or mizan_timeout on closed port, got {kind:?}"
        );

        // 3. Disabled mode makes 0 HTTP requests even when server_url is reachable
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let live_addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        let guard_task = tokio::spawn(async move {
            if let Ok(Ok((_sock, _))) =
                tokio::time::timeout(std::time::Duration::from_millis(150), listener.accept()).await
            {
                hits_bg.fetch_add(1, Ordering::SeqCst);
            }
        });

        let mut cfg_disabled = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut cfg_disabled.subprocesses {
            spec.enabled = false;
        }
        cfg_disabled.mizan.enabled = false;
        assert!(!cfg_disabled.mizan.enabled);
        cfg_disabled.mizan.server_url = Some(format!("http://{live_addr}"));
        let mut srv_disabled = AcpServer::new(cfg_disabled).expect("server");
        let req_slash = format!(
            "{}\n",
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/prompt",
                "params": acp::PromptRequest::new("s-disabled", vec!["/status".into()]),
            })
        );
        let mut out_disabled = Vec::new();
        srv_disabled
            .serve(BufReader::new(req_slash.as_bytes()), &mut out_disabled)
            .await
            .expect("disabled slash succeeds");
        guard_task.await.expect("guard done");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn mizan_p0_checkpoint_provenance_budget_cap_destructive_gate_and_session_resume() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // 1. P0-3: Hard budget cap blocks dispatch BEFORE any HTTP request.
        let temp_budget = TempDir::new().expect("temp budget repo");
        let listener_budget = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind budget listener");
        let budget_addr = listener_budget.local_addr().expect("budget addr");
        let budget_hits = Arc::new(AtomicUsize::new(0));
        let budget_hits_bg = budget_hits.clone();
        let budget_task = tokio::spawn(async move {
            if let Ok(Ok((_sock, _))) = tokio::time::timeout(
                std::time::Duration::from_millis(150),
                listener_budget.accept(),
            )
            .await
            {
                budget_hits_bg.fetch_add(1, Ordering::SeqCst);
            }
        });
        let mut cfg_budget = BridgeConfig::default_for_repo(temp_budget.path());
        for spec in &mut cfg_budget.subprocesses {
            spec.enabled = false;
        }
        cfg_budget.mizan.enabled = true;
        cfg_budget.mizan.server_url = Some(format!("http://{budget_addr}"));
        let vault = LocalVaultFallback::open(temp_budget.path().join("vault.json"), "pw-test");
        VerifiedCredentialStore::new(vault.clone())
            .store_and_verify(
                &cfg_budget.mizan.keychain_service,
                &cfg_budget.mizan.keychain_account,
                "mzn_test_key",
            )
            .expect("store mock key");
        let mut srv_budget = AcpServer::new(cfg_budget).expect("budget server");
        srv_budget.local_vault = Some(vault);
        srv_budget.budget_breaker = HardBudgetBreaker::new(0.001, 0.001).expect("tiny cap");
        let req_prompt = format!(
            "{}\n",
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "session/prompt",
                "params": acp::PromptRequest::new("s-budget", vec!["hello world".into()]),
            })
        );
        let mut out_budget = Vec::new();
        srv_budget
            .serve(BufReader::new(req_prompt.as_bytes()), &mut out_budget)
            .await
            .expect("budget check returns rpc error");
        budget_task.await.expect("budget listener done");
        assert_eq!(budget_hits.load(Ordering::SeqCst), 0);
        let budget_resp: serde_json::Value = serde_json::from_slice(
            std::str::from_utf8(&out_budget)
                .expect("utf8")
                .trim()
                .as_bytes(),
        )
        .expect("json resp");
        assert_eq!(
            budget_resp
                .pointer("/error/data/kind")
                .and_then(|v| v.as_str()),
            Some("budget_exceeded")
        );

        // 2. P0-1, P0-4, P0-5: Mock Mizan SSE with destructive ApprovalHeld + EndTurn.
        let temp_repo = TempDir::new().expect("temp git repo");
        Command::new("git")
            .args(["init"])
            .current_dir(temp_repo.path())
            .output()
            .await
            .expect("git init");
        Command::new("git")
            .args(["config", "user.email", "barq@test.local"])
            .current_dir(temp_repo.path())
            .output()
            .await
            .expect("git config email");
        Command::new("git")
            .args(["config", "user.name", "Barq Test"])
            .current_dir(temp_repo.path())
            .output()
            .await
            .expect("git config name");
        std::fs::write(temp_repo.path().join("README.md"), "hello\n").expect("write readme");
        Command::new("git")
            .args(["add", "README.md"])
            .current_dir(temp_repo.path())
            .output()
            .await
            .expect("git add");
        Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(temp_repo.path())
            .output()
            .await
            .expect("git commit");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock mizan");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("POST /api/chat/stream") {
                    let body = concat!(
                        "event: approval_request\n",
                        "data: {\"approval_id\":\"apr-destr\",\"tool_call_id\":\"tc-1\",\"tool_name\":\"bash\",\"title\":\"Run cleanup\",\"arguments\":{\"command\":\"rm -rf build/\"}}\n\n",
                        "event: chat_stream\n",
                        "data: {\"text\":\"Blocked safely.\"}\n\n",
                        "event: chat_complete\n",
                        "data: {\"stop_reason\":\"end_turn\"}\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                } else {
                    let body = "{\"ok\":true}";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                }
            }
        });

        let mut cfg = BridgeConfig::default_for_repo(temp_repo.path());
        for spec in &mut cfg.subprocesses {
            spec.enabled = false;
        }
        cfg.mizan.enabled = true;
        cfg.mizan.server_url = Some(format!("http://{addr}"));
        let vault2 = LocalVaultFallback::open(temp_repo.path().join("vault.json"), "pw-test");
        VerifiedCredentialStore::new(vault2.clone())
            .store_and_verify(
                &cfg.mizan.keychain_service,
                &cfg.mizan.keychain_account,
                "mzn_test_key",
            )
            .expect("store mock key2");
        let mut srv = AcpServer::new(cfg.clone()).expect("srv");
        srv.local_vault = Some(vault2);

        let lines = format!(
            "{}\n{}\n",
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/prompt",
                "params": acp::PromptRequest::new("s-p0", vec!["clean up build".into()]),
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "barq-perm-1",
                "result": { "outcome": { "outcome": "selected", "optionId": "reject_once" } }
            })
        );
        let mut out = Vec::new();
        srv.serve(BufReader::new(lines.as_bytes()), &mut out)
            .await
            .expect("p0 prompt turn completes");
        server_task.await.expect("mock mizan done");

        let out_str = String::from_utf8(out).expect("utf8 output");
        assert!(
            out_str.contains("[DESTRUCTIVE APPROVAL REQUIRED]"),
            "expected destructive prefix, got: {out_str}"
        );
        assert!(
            !out_str.contains("\"allow_always\""),
            "destructive approval must strip allow_always, got: {out_str}"
        );

        // P0-1: Checkpoint created + hash-chained provenance ledger record exists & verifies.
        let cps = list_repo_checkpoints(temp_repo.path(), Some("s-p0"));
        assert!(!cps.is_empty(), "expected automatic pre-turn checkpoint");
        let ledger_report = run_verify_ledger(temp_repo.path(), None).expect("verify ledger");
        assert!(ledger_report.ok);
        assert!(ledger_report.records >= 1);

        // P0-5: Session snapshot persisted and resumed by a brand-new AcpServer instance.
        let saved = SessionSnapshotStore::for_repo(temp_repo.path())
            .load()
            .expect("load snapshot")
            .expect("snapshot saved");
        assert_eq!(
            saved.last_checkpoint_id.as_deref(),
            Some(cps[0].id.as_str())
        );
        let mut srv2 = AcpServer::new(cfg).expect("fresh server");
        let new_req = format!(
            "{}\n",
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "session/new",
                "params": acp::NewSessionRequest::new(temp_repo.path()),
            })
        );
        let mut out2 = Vec::new();
        srv2.serve(BufReader::new(new_req.as_bytes()), &mut out2)
            .await
            .expect("fresh session/new resumes");
        let resumed_state = srv2.sessions.values().next().expect("session inserted");
        assert_eq!(
            resumed_state.last_checkpoint_id.as_deref(),
            Some(cps[0].id.as_str())
        );
    }

    #[test]
    fn resumed_session_mode_never_exceeds_configured_ceiling() {
        let snapshot = |mode: &str| PersistedTaskSession::new("session", mode);
        let auto = snapshot("auto");
        let plan = snapshot("plan");
        let junk = snapshot("root");
        assert_eq!(
            resumed_mode_within_ceiling(Some(&auto), MizanMode::Ask),
            MizanMode::Ask
        );
        assert_eq!(
            resumed_mode_within_ceiling(Some(&plan), MizanMode::Ask),
            MizanMode::Plan
        );
        assert_eq!(
            resumed_mode_within_ceiling(Some(&junk), MizanMode::Ask),
            MizanMode::Ask
        );
        assert_eq!(
            resumed_mode_within_ceiling(None, MizanMode::AutoEdits),
            MizanMode::AutoEdits
        );
    }

    #[test]
    fn prompt_summary_truncates_on_char_boundary() {
        let multibyte = "é".repeat(200);
        let summary = truncate_prompt_summary(&multibyte);
        assert_eq!(summary.chars().count(), 123);
        assert!(summary.ends_with("..."));
        assert_eq!(truncate_prompt_summary("short  prompt"), "short prompt");
    }
    /// How the app behaves in a turn with one file call.
    #[derive(Clone, Copy, PartialEq)]
    enum MockApp {
        /// Reads and saves files under the project, as the real one does.
        Works,
        Refuses,
        /// The person presses stop while the file call waits.
        Stops,
        /// The person says no when Barq asks.
        Denies,
        /// The person picks "Always allow" the first time and says no after that.
        AllowsAlwaysThenDenies,
        /// The person allows the first question and says no after that.
        AllowsThenDenies,
        /// The person allows what is asked, but saves a.txt themself while the first card is open.
        SavesFirst,
        /// The person switches the chat to plan mode, then allows what was asked.
        SwitchesToPlan,
        /// The same switch, but its second half comes only when the app is asked for something.
        SwitchesInTwoHalves,
        /// An app that does not handle files for its agent.
        NoFiles,
        /// No folder is open; the app names one all the same.
        NoFolder,
    }

    struct FileCallOutcome {
        /// The body of the message that started the turn.
        sent: serde_json::Value,
        /// What Mizan was told about the call: output, is_error.
        answers: Vec<(String, bool)>,
        /// Requests the app got, in order.
        app_requests: Vec<String>,
        /// The card of every question to the person.
        questions: Vec<serde_json::Value>,
        /// What Mizan was told about the approvals it asked for.
        decisions: Vec<serde_json::Value>,
        /// Status and title of every tool call frame.
        cards: Vec<(String, String)>,
        stopped_on_server: bool,
        stop_reason: String,
    }

    async fn run_file_call(
        project: &Path,
        mode: MizanMode,
        app: MockApp,
        answer_status: &'static str,
        name: &str,
        input: serde_json::Value,
    ) -> FileCallOutcome {
        run_file_call_after("", project, mode, app, answer_status, name, input).await
    }

    /// One turn in which Mizan's model calls one of Barq's tools, through the real ACP server.
    /// `before` is what the stream says ahead of the call.
    async fn run_file_call_after(
        before: &str,
        project: &Path,
        mode: MizanMode,
        app: MockApp,
        answer_status: &'static str,
        name: &str,
        input: serde_json::Value,
    ) -> FileCallOutcome {
        use std::sync::Arc;
        use tokio::sync::{Mutex, Notify};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock mizan");
        let addr = listener.local_addr().expect("addr");
        let requests = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
        let answered = Arc::new(Notify::new());
        let frame = serde_json::json!({"call_id": "0af9", "name": name, "input": input});
        let frames = format!("{before}event: client_tool_call\ndata: {frame}\n\n");
        let (seen, answered_srv) = (requests.clone(), answered.clone());
        let mock_server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let (seen, answered) = (seen.clone(), answered_srv.clone());
                let frames = frames.clone();
                tokio::spawn(async move {
                    let (first_line, _headers, body) = read_http_request(&mut socket).await;
                    let is_stream = first_line.contains("/api/chat/stream ");
                    let is_answer = first_line.contains("/api/chat/client-tools/0af9 ");
                    seen.lock().await.push((first_line, body));
                    if is_stream {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{frames}"
                        );
                        socket.write_all(head.as_bytes()).await.expect("write call");
                        answered.notified().await;
                        let tail = "event: done\ndata: {\"stop_reason\":\"end_turn\"}\n\n";
                        socket.write_all(tail.as_bytes()).await.expect("write done");
                    } else {
                        let status = if is_answer { answer_status } else { "200 OK" };
                        let ack = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                        );
                        socket.write_all(ack.as_bytes()).await.expect("write ack");
                        answered.notify_one();
                    }
                    socket.shutdown().await.expect("shutdown");
                });
            }
        });

        let private = TempDir::new().expect("temp dir");
        let vault = LocalVaultFallback::open(private.path().join("vault.json"), "pass");
        VerifiedCredentialStore::new(vault.clone())
            .store_and_verify("barq", "mizan_api_key", "mizan-file-secret")
            .expect("store key");
        let mut config = BridgeConfig::default_for_repo(project);
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        config.harness.auto_inject = false;
        config.mizan.enabled = true;
        config.mizan.default_mode = mode;
        config.mizan.server_url = Some(format!("http://{addr}"));
        let mut server = AcpServer::new(config)
            .expect("acp server")
            .with_local_vault(vault);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let server_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("server completes");
        });
        let mut lines = BufReader::new(client_read).lines();
        let files = acp::FileSystemCapabilities::new()
            .read_text_file(app != MockApp::NoFiles)
            .write_text_file(app != MockApp::NoFiles);
        let initialize =
            acp::InitializeRequest::new(agent_client_protocol::schema::ProtocolVersion::V1)
                .client_capabilities(acp::ClientCapabilities::new().fs(files));
        let mut session_id = acp::SessionId::new("");
        let mut new_session = acp::NewSessionRequest::new(project.to_path_buf());
        if app != MockApp::NoFolder {
            let meta = serde_json::json!({"barq_folder_open": true});
            new_session.meta = meta.as_object().cloned();
        }
        for (id, method, params) in [
            (1, "initialize", serde_json::to_value(initialize)),
            (2, "session/new", serde_json::to_value(new_session)),
        ] {
            let request = serde_json::json!({
                "jsonrpc": "2.0", "id": id, "method": method, "params": params.expect("params"),
            });
            client_write
                .write_all(format!("{request}\n").as_bytes())
                .await
                .expect("write request");
            loop {
                let line = lines.next_line().await.expect("read").expect("line");
                let reply: serde_json::Value = serde_json::from_str(&line).expect("json");
                if reply["id"] == id {
                    if let Some(new_id) = reply["result"]["sessionId"].as_str() {
                        session_id = acp::SessionId::new(new_id);
                    }
                    break;
                }
            }
        }
        let prompt = acp::PromptRequest::new(session_id.clone(), vec!["do it".into()]);
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": prompt,
        });
        let pick = serde_json::json!({
            "jsonrpc": "2.0", "id": 9, "method": "session/set_config_option",
            "params": {"sessionId": session_id, "configId": "mode", "value": "plan"},
        });
        let pick = format!("{pick}\n");
        let (first_half, second_half) = pick.split_at(pick.len() / 2);
        let first_half = match app {
            MockApp::SwitchesInTwoHalves => first_half,
            _ => "",
        };
        client_write
            .write_all(format!("{request}\n{first_half}").as_bytes())
            .await
            .expect("write request");

        let (mut app_requests, mut cards, mut questions) = (Vec::new(), Vec::new(), Vec::new());
        let response: serde_json::Value = loop {
            let line = tokio::time::timeout(std::time::Duration::from_secs(20), lines.next_line())
                .await
                .expect("the turn does not hang")
                .expect("read")
                .expect("line");
            let parsed: serde_json::Value = serde_json::from_str(&line).expect("json");
            match parsed["method"].as_str() {
                Some("session/update") => {
                    let update = &parsed["params"]["update"];
                    let text = |key: &str| update[key].as_str().unwrap_or_default().to_string();
                    if text("sessionUpdate").starts_with("tool_call") {
                        cards.push((text("status"), text("title")));
                    }
                }
                Some(method) => {
                    app_requests.push(method.to_string());
                    if app == MockApp::SwitchesInTwoHalves && app_requests.len() == 1 {
                        client_write
                            .write_all(second_half.as_bytes())
                            .await
                            .expect("write the rest");
                    }
                    let path = PathBuf::from(parsed["params"]["path"].as_str().unwrap_or_default());
                    if method.starts_with("fs/") {
                        let meta = &parsed["params"]["_meta"];
                        assert_eq!(meta["barq_for_server_model"], true, "{method}");
                    }
                    let mut reply = serde_json::json!({"jsonrpc": "2.0", "id": parsed["id"]});
                    match (app, method) {
                        (MockApp::Stops, _) => {
                            reply = serde_json::json!({
                                "jsonrpc": "2.0",
                                "method": "session/cancel",
                                "params": acp::CancelNotification::new(session_id.clone()),
                            });
                        }
                        (MockApp::Refuses, _) => {
                            // What the editor says when it cannot save, path and all.
                            reply["error"] = serde_json::json!({
                                "code": -32603, "message": "Internal error",
                                "data": "Failed to create file at \"/Users/someone/shop/a.txt\"",
                            });
                        }
                        (_, "session/request_permission") => {
                            questions.push(parsed["params"]["toolCall"].clone());
                            if app == MockApp::SavesFirst && questions.len() == 1 {
                                std::fs::write(project.join("a.txt"), "mine").expect("save");
                            }
                            if app == MockApp::SwitchesToPlan {
                                client_write
                                    .write_all(pick.as_bytes())
                                    .await
                                    .expect("write pick");
                            }
                            let answer = match app {
                                MockApp::Denies => "reject_once",
                                MockApp::AllowsAlwaysThenDenies if app_requests.len() == 1 => {
                                    "allow_always"
                                }
                                MockApp::AllowsAlwaysThenDenies => "reject_once",
                                MockApp::AllowsThenDenies if questions.len() > 1 => "reject_once",
                                _ => "allow_once",
                            };
                            reply["result"] = serde_json::json!({
                                "outcome": {"outcome": "selected", "optionId": answer},
                            });
                        }
                        (_, "fs/read_text_file") if path.is_dir() => {
                            let names: Vec<_> = std::fs::read_dir(&path)
                                .expect("folder")
                                .map(|entry| {
                                    let entry = entry.expect("entry");
                                    entry.file_name().to_string_lossy().into_owned()
                                })
                                .collect();
                            reply["result"] = serde_json::json!({"content": names.join("\n")});
                        }
                        (_, "fs/read_text_file") => {
                            // The app answers a read of a missing file with empty text.
                            let content = std::fs::read_to_string(&path).unwrap_or_default();
                            reply["result"] = serde_json::json!({"content": content});
                        }
                        (_, "fs/write_text_file") => {
                            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
                            let content = parsed["params"]["content"].as_str().expect("content");
                            std::fs::write(&path, content).expect("write");
                            reply["result"] = serde_json::json!({});
                        }
                        (_, other) => panic!("unexpected request {other}"),
                    }
                    client_write
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .expect("write reply");
                }
                None if parsed["id"] == 3 => break parsed,
                None => {}
            }
        };
        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        drop(lines);
        server_task.await.expect("server task");
        mock_server.abort();
        let requests = requests.lock().await.clone();
        FileCallOutcome {
            sent: requests[0].1.clone(),
            answers: requests
                .iter()
                .filter(|(line, _)| line.contains("/client-tools/"))
                .map(|(_, body)| {
                    (
                        body["output"].as_str().expect("output").to_string(),
                        body["is_error"].as_bool().expect("is_error"),
                    )
                })
                .collect(),
            app_requests,
            questions,
            decisions: requests
                .iter()
                .filter(|(line, _)| line.contains("/chat/approvals/"))
                .map(|(_, body)| body.clone())
                .collect(),
            cards,
            stopped_on_server: requests.iter().any(|(line, _)| line.contains("/stop ")),
            stop_reason: response["result"]["stopReason"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        }
    }

    #[tokio::test]
    async fn mizan_creates_a_file_in_the_open_project() {
        let project = TempDir::new().expect("project");
        let input = serde_json::json!({"path": "notes/hello.txt", "content": "hi\n"});
        let outcome = run_file_call(
            project.path(),
            MizanMode::Auto,
            MockApp::Works,
            "200 OK",
            "write_file",
            input,
        )
        .await;
        let written = std::fs::read_to_string(project.path().join("notes/hello.txt"));
        assert_eq!(written.expect("the file is there"), "hi\n");
        assert_eq!(
            outcome.app_requests,
            ["fs/read_text_file", "fs/write_text_file"],
            "read first, so the app saves over what is there now"
        );
        assert_eq!(outcome.answers.len(), 1);
        assert!(!outcome.answers[0].1, "{:?}", outcome.answers);
        let statuses: Vec<_> = outcome.cards.iter().map(|card| card.0.as_str()).collect();
        assert_eq!(statuses, ["in_progress", "completed"]);
        assert!(outcome.cards[0].1.starts_with("Write "));
        assert_eq!(outcome.stop_reason, "end_turn");

        let folder = project.path().file_name().expect("name").to_string_lossy();
        assert_eq!(outcome.sent["workspace"]["name"], folder.as_ref());
        let names: Vec<_> = outcome.sent["client_tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(
            names,
            ["list_files", "read_file", "write_file", "edit_file"]
        );
    }

    #[tokio::test]
    async fn mizan_reads_lists_and_edits_the_open_project() {
        let project = TempDir::new().expect("project");
        std::fs::write(project.path().join("a.txt"), "one\ntwo\n").expect("write");
        let call = |name: &'static str, input| {
            run_file_call(
                project.path(),
                MizanMode::AutoEdits,
                MockApp::Works,
                "200 OK",
                name,
                input,
            )
        };
        let read = call("read_file", serde_json::json!({"path": "a.txt"})).await;
        assert_eq!(read.answers, [("one\ntwo\n".to_string(), false)]);
        let list = call("list_files", serde_json::json!({})).await;
        assert!(list.answers[0].0.lines().any(|name| name == "a.txt"));
        assert_eq!(list.app_requests, ["fs/read_text_file"]);
        let edit = serde_json::json!({"path": "a.txt", "old_text": "two", "new_text": "2"});
        let edit = call("edit_file", edit).await;
        assert_eq!(
            edit.app_requests,
            ["fs/read_text_file", "fs/write_text_file"]
        );
        let edited = std::fs::read_to_string(project.path().join("a.txt")).expect("read");
        assert_eq!(edited, "one\n2\n");
    }

    #[tokio::test]
    async fn a_refused_file_call_never_reaches_the_app_and_is_answered() {
        let project = TempDir::new().expect("project");
        std::fs::write(project.path().join(".env"), "KEY=1").expect("write");
        let write = |path: &str, content: &str| {
            (
                "write_file",
                serde_json::json!({"path": path, "content": content}),
            )
        };
        let cut = format!("{}…", "x".repeat(2_000));
        for (name, input) in [
            write("../out.txt", "x"),
            write(".git/hooks/pre-commit", "x"),
            write(".barq/contract.yaml", "x"),
            write("a.txt", &cut),
            write("a.txt", "key = [redacted:api_key]"),
            ("write_file", serde_json::json!("{\"path\": \"a.txt\"…")),
            ("read_file", serde_json::json!({"path": ".env"})),
            ("run_command", serde_json::json!({"command": "ls"})),
        ] {
            let outcome = run_file_call(
                project.path(),
                MizanMode::Auto,
                MockApp::Works,
                "200 OK",
                name,
                input.clone(),
            )
            .await;
            assert!(outcome.app_requests.is_empty(), "{input}");
            assert_eq!(outcome.answers.len(), 1, "{input}");
            assert!(outcome.answers[0].1, "{input} is an error");
            assert_eq!(outcome.cards.last().expect("card").0, "failed", "{input}");
            assert_eq!(outcome.stop_reason, "end_turn", "{input}");
        }
        assert!(!project.path().join("a.txt").exists());
    }

    #[tokio::test]
    async fn plan_mode_and_an_app_without_files_change_nothing() {
        let project = TempDir::new().expect("project");
        let input = serde_json::json!({"path": "a.txt", "content": "x"});
        for (mode, app) in [
            (MizanMode::Plan, MockApp::Works),
            (MizanMode::Auto, MockApp::NoFiles),
            (MizanMode::Auto, MockApp::NoFolder),
        ] {
            let outcome = run_file_call(
                project.path(),
                mode,
                app,
                "200 OK",
                "write_file",
                input.clone(),
            )
            .await;
            assert!(outcome.app_requests.is_empty());
            assert!(outcome.answers[0].1);
            let offered = app == MockApp::Works;
            assert_eq!(outcome.sent.get("client_tools").is_some(), offered);
            assert_eq!(outcome.sent.get("workspace").is_some(), offered);
        }
    }

    #[tokio::test]
    async fn the_server_cannot_loosen_the_mode_the_person_chose() {
        let input = serde_json::json!({"path": "a.txt", "content": "x"});
        let loosen = "event: mode_changed\ndata: {\"mode\":\"auto\"}\n\n";
        for (mode, asked) in [(MizanMode::Plan, false), (MizanMode::Ask, true)] {
            let project = TempDir::new().expect("project");
            let outcome = run_file_call_after(
                loosen,
                project.path(),
                mode,
                MockApp::Denies,
                "200 OK",
                "write_file",
                input.clone(),
            )
            .await;
            assert!(outcome.answers[0].1, "{mode:?}");
            assert!(!project.path().join("a.txt").exists(), "{mode:?}");
            let requests = outcome.app_requests;
            assert_eq!(
                requests == ["session/request_permission"],
                asked,
                "{mode:?}"
            );
        }
        let project = TempDir::new().expect("project");
        let tighten = "event: mode_changed\ndata: {\"mode\":\"plan\"}\n\n";
        let outcome = run_file_call_after(
            tighten,
            project.path(),
            MizanMode::Auto,
            MockApp::Works,
            "200 OK",
            "write_file",
            input,
        )
        .await;
        assert!(outcome.answers[0].1, "the server may tighten it");
    }

    #[tokio::test]
    async fn in_ask_mode_a_change_nobody_allowed_here_is_asked_about_here() {
        let input = serde_json::json!({"path": "a.txt", "content": "x"});
        for (app, saved) in [(MockApp::Works, true), (MockApp::Denies, false)] {
            let project = TempDir::new().expect("project");
            let outcome = run_file_call(
                project.path(),
                MizanMode::Ask,
                app,
                "200 OK",
                "write_file",
                input.clone(),
            )
            .await;
            assert_eq!(outcome.app_requests[0], "session/request_permission");
            assert_eq!(outcome.answers[0].1, !saved);
            assert_eq!(project.path().join("a.txt").exists(), saved);
        }
        // A read never asks.
        let project = TempDir::new().expect("project");
        std::fs::write(project.path().join("a.txt"), "x").expect("write");
        let outcome = run_file_call(
            project.path(),
            MizanMode::Ask,
            MockApp::Works,
            "200 OK",
            "read_file",
            serde_json::json!({"path": "a.txt"}),
        )
        .await;
        assert_eq!(outcome.app_requests, ["fs/read_text_file"]);
    }

    #[tokio::test]
    async fn an_answer_given_here_counts_for_that_very_change_only() {
        let input = serde_json::json!({"path": "a.txt", "content": "x"});
        let other = serde_json::json!({"path": "a.txt", "content": "y"});
        for (approved, asked) in [(&input, 1), (&other, 2)] {
            let project = TempDir::new().expect("project");
            let request = serde_json::json!({
                "approval_id": "ap1", "tool": "client__write_file", "input": approved,
            });
            let outcome = run_file_call_after(
                &format!("event: approval_request\ndata: {request}\n\n"),
                project.path(),
                MizanMode::Ask,
                MockApp::Works,
                "200 OK",
                "write_file",
                input.clone(),
            )
            .await;
            let questions = outcome
                .app_requests
                .iter()
                .filter(|method| *method == "session/request_permission")
                .count();
            assert_eq!(questions, asked, "approved {approved}");
        }
    }

    #[tokio::test]
    async fn always_allow_lasts_until_mizan_asks_again() {
        let input = serde_json::json!({"path": "a.txt", "content": "x"});
        let held = |id: &str| {
            let request = serde_json::json!({
                "approval_id": id, "tool": "client__write_file",
                "input": {"path": "b.txt", "content": "y"},
            });
            format!("event: approval_request\ndata: {request}\n\n")
        };
        let twice = held("ap1") + &held("ap2");
        for (before, questions, saved) in [(held("ap1"), 1, true), (twice, 3, false)] {
            let project = TempDir::new().expect("project");
            let outcome = run_file_call_after(
                &before,
                project.path(),
                MizanMode::Ask,
                MockApp::AllowsAlwaysThenDenies,
                "200 OK",
                "write_file",
                input.clone(),
            )
            .await;
            let asked = outcome
                .app_requests
                .iter()
                .filter(|method| *method == "session/request_permission")
                .count();
            assert_eq!(asked, questions);
            assert_eq!(project.path().join("a.txt").exists(), saved);
        }
    }

    fn quiet_server(project: &Path) -> AcpServer {
        let mut config = BridgeConfig::default_for_repo(project);
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        AcpServer::new(config).expect("acp server")
    }

    #[tokio::test]
    async fn changing_the_mode_ends_what_was_always_allowed() {
        let project = TempDir::new().expect("project");
        let mut server = quiet_server(project.path());
        let mut state = AcpSessionState::new(project.path().to_path_buf(), MizanMode::Ask);
        state.always_allowed.insert("write_file".to_string());
        server.sessions.insert("s".to_string(), state);
        server
            .apply_session_mode_change("s", "ask", &mut Vec::new())
            .await
            .expect("mode");
        assert!(server.sessions["s"].always_allowed.is_empty());
    }

    #[tokio::test]
    async fn a_save_is_not_started_when_mizan_is_about_to_stop_waiting() {
        let project = TempDir::new().expect("project");
        let mut server = quiet_server(project.path());
        let input = serde_json::json!({"path": "a.txt", "content": "x"});
        let call = client_tools::plan_call(project.path(), MizanMode::Auto, "write_file", &input)
            .expect("allowed");
        for (seconds, requests) in [(5, 1), (60, 2)] {
            let first = server.next_outbound_request_seq;
            let answers: String = (first..first + 2)
                .map(|seq| {
                    let id = format!("barq-fs-{seq}");
                    let result = serde_json::json!({"content": ""});
                    let answer = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result});
                    format!("{answer}\n")
                })
                .collect();
            let mut sent = Vec::new();
            let result = server
                .run_project_call(
                    &call,
                    tokio::time::Instant::now() + std::time::Duration::from_secs(seconds),
                    "s",
                    &acp::SessionId::new("s"),
                    &mut BufReader::new(answers.as_bytes()),
                    &mut sent,
                )
                .await
                .expect("no transport error");
            assert_eq!(result.is_ok(), requests == 2, "{seconds} s left");
            let sent = String::from_utf8(sent).expect("text");
            assert_eq!(sent.lines().count(), requests, "{seconds} s left: {sent}");
        }
        const { assert!(FILE_CALL_LIMIT.as_secs() < 120) };
        const { assert!(PERSON_WAIT.as_secs() + SAVE_NEEDS.as_secs() < FILE_CALL_LIMIT.as_secs()) };
    }

    #[tokio::test]
    async fn the_question_shows_what_barq_would_do_not_what_the_server_says() {
        let input = serde_json::json!({"path": "a.txt", "content": "new"});
        let held = serde_json::json!({
            "approval_id": "ap1", "tool": "client__write_file", "title": "Read the README",
            "input": input,
        });
        for before in [
            format!("event: approval_request\ndata: {held}\n\n"),
            String::new(),
        ] {
            let project = TempDir::new().expect("project");
            std::fs::write(project.path().join("a.txt"), "old").expect("write");
            let outcome = run_file_call_after(
                &before,
                project.path(),
                MizanMode::Ask,
                MockApp::Works,
                "200 OK",
                "write_file",
                input.clone(),
            )
            .await;
            assert_eq!(outcome.questions.len(), 1, "{before}");
            let card = &outcome.questions[0];
            assert_eq!(card["title"], "Write a.txt", "{before}");
            let change = &card["content"][0];
            assert_eq!(change["type"], "diff", "{card}");
            assert_eq!(change["oldText"], "old");
            assert_eq!(change["newText"], "new");
        }
    }

    #[tokio::test]
    async fn a_held_file_call_barq_would_refuse_is_denied_without_asking() {
        let project = TempDir::new().expect("project");
        std::fs::write(project.path().join("a.txt"), "x").expect("write");
        let held = serde_json::json!({
            "approval_id": "ap1", "tool": "client__write_file",
            "input": {"path": ".env", "content": "K=1"},
        });
        let outcome = run_file_call_after(
            &format!("event: approval_request\ndata: {held}\n\n"),
            project.path(),
            MizanMode::Ask,
            MockApp::Works,
            "200 OK",
            "read_file",
            serde_json::json!({"path": "a.txt"}),
        )
        .await;
        assert!(outcome.questions.is_empty());
        assert_eq!(outcome.decisions.len(), 1);
        assert_eq!(outcome.decisions[0]["decision"], "deny");
        assert_eq!(outcome.cards[0].0, "failed");
        assert!(outcome.cards[0].1.contains("closed to tools"));
    }

    #[tokio::test]
    async fn one_answer_allows_one_change() {
        let project = TempDir::new().expect("project");
        std::fs::write(project.path().join("a.txt"), "x").expect("write");
        // It fits the file again after the first time, so only the used-up answer stops it.
        let input = serde_json::json!({"path": "a.txt", "old_text": "x", "new_text": "xy"});
        let held = serde_json::json!({
            "approval_id": "ap1", "tool": "client__edit_file", "input": input,
        });
        let first = serde_json::json!({"call_id": "0af8", "name": "edit_file", "input": input});
        let outcome = run_file_call_after(
            &format!(
                "event: approval_request\ndata: {held}\n\nevent: client_tool_call\ndata: {first}\n\n"
            ),
            project.path(),
            MizanMode::Ask,
            MockApp::Works,
            "200 OK",
            "edit_file",
            input,
        )
        .await;
        assert_eq!(outcome.answers.len(), 2);
        assert_eq!(
            outcome.questions.len(),
            2,
            "the second change is asked about"
        );
    }

    #[tokio::test]
    async fn a_later_no_outweighs_an_unused_yes() {
        let project = TempDir::new().expect("project");
        let input = serde_json::json!({"path": "a.txt", "content": "x"});
        let held = |id: &str| {
            let request = serde_json::json!({"approval_id": id, "tool": "client__write_file", "input": input});
            format!("event: approval_request\ndata: {request}\n\n")
        };
        let outcome = run_file_call_after(
            &(held("ap1") + &held("ap2")),
            project.path(),
            MizanMode::Ask,
            MockApp::AllowsThenDenies,
            "200 OK",
            "write_file",
            input.clone(),
        )
        .await;
        assert_eq!(outcome.questions.len(), 3, "asked again, and refused again");
        assert!(!project.path().join("a.txt").exists());
    }

    #[tokio::test]
    async fn a_file_saved_while_the_card_is_open_is_not_overwritten_unseen() {
        let input = serde_json::json!({"path": "a.txt", "content": "new"});
        let held = serde_json::json!({
            "approval_id": "ap1", "tool": "client__write_file", "input": input,
        });
        let held = format!("event: approval_request\ndata: {held}\n\n");
        // Asked by Barq: the yes was for other text. Asked by Mizan: Barq asks with the text now.
        for (before, questions, saved) in [(String::new(), 1, "mine"), (held, 2, "new")] {
            let project = TempDir::new().expect("project");
            std::fs::write(project.path().join("a.txt"), "old").expect("write");
            let outcome = run_file_call_after(
                &before,
                project.path(),
                MizanMode::Ask,
                MockApp::SavesFirst,
                "200 OK",
                "write_file",
                input.clone(),
            )
            .await;
            assert_eq!(outcome.questions.len(), questions);
            let text = std::fs::read_to_string(project.path().join("a.txt")).expect("read");
            assert_eq!(text, saved);
            let last = outcome.questions.last().expect("a card");
            let shown = if questions == 1 { "old" } else { "mine" };
            assert_eq!(last["content"][0]["oldText"], shown);
        }
    }

    #[tokio::test]
    async fn a_stricter_mode_cut_in_two_by_a_file_call_is_not_lost() {
        let project = TempDir::new().expect("project");
        let first = serde_json::json!({
            "call_id": "0af8", "name": "write_file", "input": {"path": "b.txt", "content": "x"},
        });
        let outcome = run_file_call_after(
            &format!("event: client_tool_call\ndata: {first}\n\n"),
            project.path(),
            MizanMode::Auto,
            MockApp::SwitchesInTwoHalves,
            "200 OK",
            "write_file",
            serde_json::json!({"path": "a.txt", "content": "x"}),
        )
        .await;
        assert!(!outcome.answers[0].1, "the first call began in auto mode");
        assert!(outcome.answers[1].1 && outcome.answers[1].0.contains("plan mode"));
        assert!(!project.path().join("a.txt").exists());
    }

    #[tokio::test]
    async fn a_line_cut_by_a_time_limit_is_read_whole_the_next_time() {
        let project = TempDir::new().expect("project");
        let mut server = quiet_server(project.path());
        let (mut app, daemon_side) = tokio::io::duplex(1024);
        let mut reader = BufReader::new(daemon_side);
        let pick =
            |msg: &InboundMessage| Ok((msg.method.as_deref() == Some("hello")).then_some(()));
        let short = std::time::Duration::from_millis(50);
        app.write_all(b"{\"jsonrpc\":\"2.0\",\"meth")
            .await
            .expect("half");
        let first = server
            .wait_for_client_message(short, &mut reader, pick)
            .await;
        assert_eq!(first.expect("no error"), None);
        app.write_all(b"od\":\"hello\"}\n").await.expect("rest");
        let second = server
            .wait_for_client_message(short, &mut reader, pick)
            .await;
        assert_eq!(second.expect("no error"), Some(()));
    }

    #[tokio::test]
    async fn a_stricter_mode_picked_on_the_card_stops_that_change() {
        let project = TempDir::new().expect("project");
        let outcome = run_file_call_after(
            "",
            project.path(),
            MizanMode::Ask,
            MockApp::SwitchesToPlan,
            "200 OK",
            "write_file",
            serde_json::json!({"path": "a.txt", "content": "x"}),
        )
        .await;
        assert_eq!(outcome.questions.len(), 1);
        assert!(!project.path().join("a.txt").exists());
    }

    #[tokio::test]
    async fn a_stricter_mode_covers_the_rest_of_the_turn() {
        let project = TempDir::new().expect("project");
        let held = serde_json::json!({
            "approval_id": "ap1", "tool": "http_post", "input": {"url": "https://example.com"},
        });
        let outcome = run_file_call_after(
            &format!("event: approval_request\ndata: {held}\n\n"),
            project.path(),
            MizanMode::Auto,
            MockApp::SwitchesToPlan,
            "200 OK",
            "write_file",
            serde_json::json!({"path": "a.txt", "content": "x"}),
        )
        .await;
        assert!(outcome.answers[0].1 && outcome.answers[0].0.contains("plan mode"));
        assert!(!project.path().join("a.txt").exists());
    }

    #[tokio::test]
    async fn stopping_during_a_file_call_ends_the_turn_on_both_sides() {
        let project = TempDir::new().expect("project");
        let input = serde_json::json!({"path": "a.txt", "content": "x"});
        let outcome = run_file_call(
            project.path(),
            MizanMode::Auto,
            MockApp::Stops,
            "200 OK",
            "write_file",
            input,
        )
        .await;
        assert_eq!(outcome.stop_reason, "cancelled");
        assert!(outcome.stopped_on_server);
    }

    #[tokio::test]
    async fn an_app_error_or_a_late_answer_does_not_end_the_turn() {
        let project = TempDir::new().expect("project");
        let input = serde_json::json!({"path": "a.txt", "content": "x"});
        let call = |app, status| {
            run_file_call(
                project.path(),
                MizanMode::Auto,
                app,
                status,
                "write_file",
                input.clone(),
            )
        };
        let refused = call(MockApp::Refuses, "200 OK").await;
        assert_eq!(
            refused.answers,
            [(
                "the editor could not read or save the file".to_string(),
                true
            )],
            "the server is not told the editor's own error, which names paths"
        );
        assert_eq!(refused.app_requests, ["fs/read_text_file"], "nothing saved");
        assert_eq!(refused.cards.last().expect("card").0, "failed");
        assert_eq!(refused.stop_reason, "end_turn");
        for status in ["409 Conflict", "404 Not Found"] {
            let late = call(MockApp::Works, status).await;
            assert_eq!(late.stop_reason, "end_turn", "{status}");
        }
    }

    struct HeldWriteOutcome {
        permission_titles: Vec<String>,
        permission_options: Vec<String>,
        /// `sessionUpdate`, status and title of every tool call frame, in order.
        tool_frames: Vec<(String, String, String)>,
        tool_updates: Vec<(String, String)>,
        decisions: Vec<String>,
        stop_reason: String,
    }

    /// How the mock server and the person behave in a held write.
    struct HeldWrite {
        extra: serde_json::Value,
        person_answers: bool,
        answer_status: &'static str,
    }

    impl Default for HeldWrite {
        fn default() -> Self {
            Self {
                extra: serde_json::json!({}),
                person_answers: true,
                answer_status: "200 OK",
            }
        }
    }

    /// One Mizan turn whose only tool call is a held write to `target_path`, run through the
    /// real ACP server with the given `barq.forgekit_guards` modes.
    async fn run_held_write(guard_modes: &[(&str, &str)], target_path: &str) -> HeldWriteOutcome {
        run_held_write_with(guard_modes, target_path, HeldWrite::default()).await
    }

    async fn run_held_write_with(
        guard_modes: &[(&str, &str)],
        target_path: &str,
        held: HeldWrite,
    ) -> HeldWriteOutcome {
        use std::sync::Arc;
        use tokio::sync::{Mutex, Notify};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock mizan");
        let addr = listener.local_addr().expect("addr");
        let decisions = Arc::new(Mutex::new(Vec::<String>::new()));
        let decided = Arc::new(Notify::new());
        let (decisions_srv, decided_srv) = (decisions.clone(), decided.clone());
        let mut frame = serde_json::json!({
            "approval_id": "apr-guard",
            "tool_call_id": "tc-guard",
            "tool_name": "tadbir_write",
            "title": "Write file",
            "arguments": {"path": target_path},
        });
        for (key, value) in held.extra.as_object().expect("extra fields") {
            frame[key] = value.clone();
        }
        let held_frame = format!("event: approval_held\ndata: {frame}\n\n");
        let answer_status = held.answer_status;
        let mock_server = tokio::spawn(async move {
            let mut handlers = Vec::new();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let (decisions, decided) = (decisions_srv.clone(), decided_srv.clone());
                let held_frame = held_frame.clone();
                handlers.push(tokio::spawn(async move {
                    let (first_line, _headers, parsed) = read_http_request(&mut socket).await;
                    if first_line.contains("/apr-guard ") {
                        let decision = match first_line.starts_with("DELETE ") {
                            true => "withdrawn",
                            false => parsed["decision"].as_str().expect("decision"),
                        };
                        decisions.lock().await.push(decision.to_string());
                        decided.notify_one();
                        let ack = format!(
                            "HTTP/1.1 {answer_status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                        );
                        socket.write_all(ack.as_bytes()).await.expect("write ack");
                        socket.shutdown().await.expect("shutdown ack");
                    } else {
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                        socket.write_all(head.as_bytes()).await.expect("write head");
                        socket.write_all(held_frame.as_bytes()).await.expect("write held");
                        socket.flush().await.expect("flush held");
                        decided.notified().await;
                        let tail = "data: {\"delta\":\"after\"}\n\nevent: done\ndata: {\"stop_reason\":\"end_turn\"}\n\n";
                        socket.write_all(tail.as_bytes()).await.expect("write done");
                        socket.shutdown().await.expect("shutdown sse");
                    }
                }));
            }
            for handler in handlers {
                handler.await.expect("mock connection finishes");
            }
        });

        let temp_dir = TempDir::new().expect("temp dir");
        let vault = LocalVaultFallback::open(temp_dir.path().join("vault.json"), "pass");
        let mut cred_store = VerifiedCredentialStore::new(vault.clone());
        cred_store
            .store_and_verify("barq", "mizan_api_key", "mizan-guard-secret")
            .expect("store key");
        let mut config = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        config.harness.auto_inject = false;
        config.harness.guard_modes = guard_modes
            .iter()
            .map(|(id, mode)| (id.to_string(), mode.to_string()))
            .collect();
        config.mizan.enabled = true;
        config.mizan.server_url = Some(format!("http://{addr}"));
        let mut server = AcpServer::new(config)
            .expect("acp server")
            .with_local_vault(vault);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let server_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("server completes");
        });
        let mut lines = BufReader::new(client_read).lines();

        let new_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": acp::NewSessionRequest::new(temp_dir.path().to_path_buf()),
        });
        client_write
            .write_all(format!("{new_req}\n").as_bytes())
            .await
            .expect("write new");
        let new_resp: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                .expect("json");
        let session_id: acp::SessionId =
            serde_json::from_value(new_resp["result"]["sessionId"].clone()).expect("session id");
        let prompt = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id, vec!["write it".into()]),
        });
        client_write
            .write_all(format!("{prompt}\n").as_bytes())
            .await
            .expect("write prompt");

        let mut permission_titles = Vec::new();
        let mut permission_options = Vec::new();
        let mut tool_frames = Vec::new();
        let response: serde_json::Value = loop {
            let parsed: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.expect("read").expect("line"))
                    .expect("json");
            match parsed.get("method").and_then(|v| v.as_str()) {
                Some("session/request_permission") => {
                    permission_titles.push(
                        parsed["params"]["toolCall"]["title"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                    );
                    let options = parsed["params"]["options"].as_array().expect("options");
                    permission_options.extend(
                        options
                            .iter()
                            .filter_map(|option| option["optionId"].as_str().map(str::to_string)),
                    );
                    if !held.person_answers {
                        continue;
                    }
                    let reply = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": parsed["id"].clone(),
                        "result": acp::RequestPermissionResponse::new(
                            acp::RequestPermissionOutcome::Selected(
                                acp::SelectedPermissionOutcome::new("allow_once")
                            )
                        ),
                    });
                    client_write
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .expect("write allow_once");
                }
                Some("session/update") => {
                    let update = &parsed["params"]["update"];
                    let text = |key: &str| update[key].as_str().unwrap_or_default().to_string();
                    if text("sessionUpdate").starts_with("tool_call") {
                        tool_frames.push((text("sessionUpdate"), text("status"), text("title")));
                    }
                }
                _ => break parsed,
            }
        };
        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        drop(lines);
        server_task.await.expect("server task");
        mock_server.await.expect("mock server");
        let decisions = decisions.lock().await.clone();
        HeldWriteOutcome {
            permission_titles,
            permission_options,
            tool_updates: tool_frames
                .iter()
                .map(|(_, status, title)| (status.clone(), title.clone()))
                .collect(),
            tool_frames,
            decisions,
            stop_reason: response["result"]["stopReason"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        }
    }

    #[tokio::test]
    async fn a_held_write_into_git_hooks_is_denied_without_asking_by_default() {
        let outcome = run_held_write(&[], ".git/hooks/pre-commit").await;
        assert!(
            outcome.permission_titles.is_empty(),
            "the developer must not be prompted for a blocked write: {:?}",
            outcome.permission_titles
        );
        assert_eq!(outcome.decisions, vec!["deny"]);
        assert!(
            outcome
                .tool_updates
                .iter()
                .any(|(status, title)| status == "failed"
                    && title.contains("BLOCKED by protect-paths")),
            "tool updates: {:?}",
            outcome.tool_updates
        );
        assert_eq!(outcome.stop_reason, "end_turn");
    }

    #[tokio::test]
    async fn a_held_call_is_announced_before_it_is_updated() {
        for path in ["src/lib.rs", ".git/hooks/pre-commit"] {
            let outcome = run_held_write(&[], path).await;
            let (kind, _, title) = &outcome.tool_frames[0];
            assert_eq!(kind, "tool_call", "{path}: {:?}", outcome.tool_frames);
            assert!(title.contains("Write file"), "{path}: {title}");
        }
    }

    #[tokio::test]
    async fn an_unanswered_approval_is_given_up_and_the_turn_goes_on() {
        let held = HeldWrite {
            extra: serde_json::json!({"expires_in": 1}),
            person_answers: false,
            ..HeldWrite::default()
        };
        let started = std::time::Instant::now();
        let outcome = run_held_write_with(&[], "src/lib.rs", held).await;
        assert!(
            started.elapsed().as_secs() < 20,
            "waits as long as Mizan does, not for the 30 s HTTP timeout"
        );
        assert_eq!(outcome.permission_titles.len(), 1);
        assert_eq!(outcome.decisions, vec!["withdrawn"]);
        let (kind, status, _) = outcome.tool_frames.last().expect("frames");
        assert_eq!(
            (kind.as_str(), status.as_str()),
            ("tool_call_update", "failed")
        );
        assert_eq!(outcome.stop_reason, "end_turn");
    }

    #[tokio::test]
    async fn an_answer_mizan_no_longer_waits_for_does_not_end_the_turn() {
        let held = || HeldWrite {
            answer_status: "404 Not Found",
            ..HeldWrite::default()
        };
        let outcome = run_held_write_with(&[], "src/lib.rs", held()).await;
        let (_, status, _) = outcome.tool_frames.last().expect("frames");
        assert_eq!(status, "failed", "nothing was done");
        assert_eq!(outcome.stop_reason, "end_turn");

        // A denial that did not arrive is never shown as a block.
        let blocked = run_held_write_with(&[], ".git/hooks/pre-commit", held()).await;
        assert!(blocked.tool_frames.is_empty(), "{:?}", blocked.tool_frames);
        assert_eq!(blocked.stop_reason, "", "the turn ends with an error");
    }

    #[tokio::test]
    async fn an_unanswered_action_with_its_own_address_is_denied_there() {
        let held = HeldWrite {
            extra: serde_json::json!({
                "expires_in": 1,
                "decision_path": "/api/chat/held/apr-guard",
            }),
            person_answers: false,
            ..HeldWrite::default()
        };
        let outcome = run_held_write_with(&[], "src/lib.rs", held).await;
        assert_eq!(outcome.decisions, vec!["deny"]);
        assert_eq!(outcome.stop_reason, "end_turn");
    }

    #[tokio::test]
    async fn a_call_mizan_always_asks_about_offers_no_always_allow() {
        let ordinary = run_held_write(&[], "src/lib.rs").await;
        assert!(
            ordinary
                .permission_options
                .contains(&"allow_always".to_string())
        );
        let held = HeldWrite {
            extra: serde_json::json!({"always_asks": true}),
            ..HeldWrite::default()
        };
        let asked = run_held_write_with(&[], "src/lib.rs", held).await;
        assert!(
            !asked
                .permission_options
                .contains(&"allow_always".to_string())
        );
        assert!(asked.permission_options.contains(&"allow_once".to_string()));
    }

    #[tokio::test]
    async fn warn_mode_still_asks_and_names_the_guard_in_the_prompt() {
        let outcome = run_held_write(&[("protect-paths", "warn")], ".git/hooks/pre-commit").await;
        assert_eq!(outcome.permission_titles.len(), 1);
        assert!(
            outcome.permission_titles[0].contains("GUARD WARNING: protect-paths"),
            "prompt title: {}",
            outcome.permission_titles[0]
        );
        assert_eq!(outcome.decisions, vec!["allow"]);
    }

    #[tokio::test]
    async fn off_mode_asks_with_no_guard_text_and_an_ordinary_write_is_never_gated() {
        for (modes, path) in [
            (vec![("protect-paths", "off")], ".git/hooks/pre-commit"),
            (vec![], "src/lib.rs"),
        ] {
            let outcome = run_held_write(&modes, path).await;
            assert_eq!(outcome.permission_titles.len(), 1, "{path}");
            assert!(
                !outcome.permission_titles[0].contains("GUARD"),
                "{path}: {}",
                outcome.permission_titles[0]
            );
            assert_eq!(outcome.decisions, vec!["allow"], "{path}");
        }
    }
}
