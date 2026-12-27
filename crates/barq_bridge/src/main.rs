use anyhow::Result;
use barq_bridge::acp::{
    append_repo_steer, build_cockpit_snapshot, evaluate_scorecard_json, list_repo_worktrees,
};
use barq_bridge::{
    AcpServer, BridgeConfig, DigestPinStore, SubprocessSupervisor, run_forge_verify,
    run_verify_ledger,
};
use barq_codegraph::{CodeGraph, CompressionLevel};
use barq_harness::contract::flat;
use barq_memory::{BarqMemory, DEFAULT_STATE_MAX_BYTES};
use barq_router::{AsyncOsKeychain, CacheAuditor, RouterError};
use barq_sandbox::{HostFilesystemLocation, SandboxPolicy, probe_sandbox_support, run_sandboxed};
use barq_worktree::ParallelWorktreeManager;
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "barq-daemon",
    about = "Headless Barq ACP v1.0 host, MCP bridge, and Hikmah/ForgeKit supervisor"
)]
struct Cli {
    /// Repository root directory (defaults to current working directory).
    #[arg(long, global = true)]
    repo: Option<PathBuf>,

    /// Path to MCP SHA-256 pin file (defaults to <repo>/.barq/mcp-pins.json).
    #[arg(long, global = true)]
    pin_file: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run the ACP v1.0 JSON-RPC 2.0 server over stdin/stdout (default).
    Serve,
    /// Verify the Hikmah hash-chained ledger.
    VerifyLedger {
        #[arg(long)]
        expect_head: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Run `forge verify` and return the 4-state verdict.
    ForgeVerify {
        #[arg(long)]
        json: bool,
    },
    /// Probe managed MCP servers and pin/verify their tool-list SHA-256 digests.
    ProbeMcp {
        #[arg(long)]
        json: bool,
    },
    /// Print Barq memory, handoff, and supervisor status.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Emit bounded SessionStart memory & handoff context.
    SessionStart {
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Toggle persistent memory on or off ("off meaning off").
    MemoryControl {
        #[arg(value_parser = ["on", "off"])]
        mode: String,
    },
    /// Run unified diagnostics across sandbox, memory ledger, handoff, MCP, and codegraph.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Incrementally index repository code into .barq/codegraph.sqlite.
    CodegraphIndex {
        #[arg(long)]
        json: bool,
    },
    /// Anti-hallucination symbol existence check (`forge atlas has` semantics).
    AtlasHas {
        symbol: String,
        #[arg(long)]
        json: bool,
    },
    /// Transitive recursive CTE blast-radius impact query for a symbol.
    Impact {
        symbol: String,
        #[arg(long, default_value_t = 6)]
        depth: u32,
        #[arg(long)]
        json: bool,
    },
    /// Hybrid BM25 + dense vector + RRF code search with token-budget compression.
    CodeSearch {
        query: String,
        #[arg(long, default_value_t = 8)]
        limit: usize,
        #[arg(long, default_value_t = 1200)]
        budget: usize,
        #[arg(long)]
        json: bool,
    },
    /// Execute a command inside the fail-closed OS kernel sandbox.
    SandboxRun {
        #[arg(required = true, trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Requirement contract (`.barq/contract.yaml`): validate it, run its gates, read the evidence.
    Contract {
        #[command(subcommand)]
        action: ContractAction,
    },
    /// Rank what changed against a revision by review risk, riskiest first (information only).
    Review {
        /// Revision to compare the working tree against.
        #[arg(long, default_value = "HEAD")]
        base: String,
        #[arg(long)]
        json: bool,
    },
    /// Emit a CockpitDaemonSnapshot JSON or status summary.
    CockpitStatus {
        #[arg(long)]
        json: bool,
    },
    /// Evaluate a benchmark suite JSON file and return pass@k / pass^k + calibration scorecard.
    Eval {
        #[arg(long)]
        suite: PathBuf,
        #[arg(long, default_value_t = 1)]
        k: usize,
        #[arg(long)]
        json: bool,
    },
    /// Provision an isolated parallel agent git worktree for a task.
    WorktreeCreate {
        task_id: String,
        #[arg(long)]
        json: bool,
    },
    /// List provisioned parallel agent worktrees for the repository.
    WorktreeList {
        #[arg(long)]
        json: bool,
    },
    /// Merge a provisioned agent worktree branch back into HEAD and clean up.
    WorktreeMerge {
        task_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Discard a provisioned agent worktree and delete its branch.
    WorktreeDiscard {
        task_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Resolve a Hikmah claim conflict by approving, superseding, or purging traces.
    ConflictResolve {
        claim_key: String,
        #[arg(value_parser = ["approve", "supersede", "purge"])]
        mode: String,
        #[arg(long)]
        value: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect OS keychain backend availability without writing credentials.
    KeychainCheck {
        #[arg(long)]
        json: bool,
    },
    /// Report Mizan readiness: key presence in the OS keychain and server health. Never prints the key.
    MizanStatus {
        #[arg(long)]
        json: bool,
    },
    /// Report the spend caps and today's spend only. The home cards run this on every new view, so
    /// it stays far lighter than `cockpit-status`, which sweeps the whole repo.
    BudgetStatus {
        #[arg(long)]
        json: bool,
    },
    /// Preview an edit's syntax validity and symbol additions/removals using CodeGraph.
    PreviewEdit {
        file: PathBuf,
        #[arg(long)]
        content_file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Query types/classes implementing a trait or base class in CodeGraph.
    Implementations {
        symbol: String,
        #[arg(long)]
        json: bool,
    },
    /// Record runtime test coverage for a symbol inside CodeGraph.
    RecordCoverage {
        symbol: String,
        test_file: String,
        #[arg(long)]
        json: bool,
    },
    /// Queue an operator steer instruction persisted under .barq/steers.jsonl.
    Steer {
        instruction: String,
        #[arg(long)]
        json: bool,
    },
    /// List recent workspace checkpoints captured before agent turns.
    CheckpointList {
        #[arg(long)]
        thread: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Rewind a workspace thread to a prior checkpoint (files or thread-only).
    CheckpointRewind {
        checkpoint_id: String,
        #[arg(long)]
        thread: String,
        #[arg(long, default_value = "files")]
        mode: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum ContractAction {
    /// Parse and validate the contract. Exits non-zero when it is missing or invalid.
    Check {
        #[arg(long)]
        json: bool,
    },
    /// Show what the stored gate evidence says about the current contract. Runs nothing.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Print one markdown page for a reviewer: gates, sign-offs and the risk-ranked changes
    /// against a revision. Needs a git repo. Runs nothing and writes nothing.
    Bundle {
        #[arg(long, default_value = "HEAD")]
        base: String,
    },
    /// Run the contract's machine gates (all, or one with --gate) and store the evidence.
    /// Each gate is a shell command from the contract file, run in the repo root as you.
    /// Exits non-zero when any gate that ran did not pass.
    Run {
        #[arg(long)]
        gate: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Record that a person decided a human gate. Needs an interactive terminal and a typed
    /// "yes"; any edit to the contract voids the signature.
    Sign {
        #[arg(long)]
        gate: String,
        /// Your name, as you want it recorded. Not checked against any identity.
        #[arg(long)]
        by: String,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

fn load_required_contract(repo_root: &Path) -> Result<barq_harness::contract::Contract> {
    barq_harness::contract::load(repo_root)?
        .ok_or_else(|| anyhow::anyhow!("no contract at {}", barq_harness::contract::CONTRACT_PATH))
}

fn print_verdict(verdict: &barq_harness::evidence::Verdict) {
    // Gate ids come from the contract file; flat() keeps a hostile one from repainting the terminal.
    let list = |ids: &[String]| {
        if ids.is_empty() {
            "-".to_string()
        } else {
            ids.iter().map(|id| flat(id)).collect::<Vec<_>>().join(", ")
        }
    };
    println!("  passed:        {}", list(&verdict.passed));
    println!("  failed:        {}", list(&verdict.failed));
    println!("  not run:       {}", list(&verdict.not_run));
    println!("  human signed:  {}", list(&verdict.signed));
    println!("  human pending: {}", list(&verdict.human_pending));
    if verdict.stale_signoffs {
        println!("  note: stored sign-offs were made against an earlier contract and were ignored");
    }
    if verdict.stale_evidence {
        println!("  note: stored evidence was made against an earlier contract and was ignored");
    }
    println!(
        "  complete:      {}",
        if verdict.complete() { "yes" } else { "no" }
    );
}

async fn handle_contract_bundle(
    repo_root: &Path,
    contract: &barq_harness::contract::Contract,
    base: &str,
) -> Result<()> {
    let evidence = barq_bridge::contract_gates::load_evidence(repo_root)?;
    let data_dir = barq_bridge::contract_gates::data_dir()?;
    let signoffs = barq_bridge::contract_gates::load_signoffs(repo_root, &data_dir)?;
    let verdict = barq_harness::evidence::evaluate(contract, evidence.as_ref())
        .with_signoffs(contract, signoffs.as_ref());
    let review =
        barq_harness::review::rank(barq_bridge::change_set::collect(repo_root, base).await?);
    print!(
        "{}",
        barq_harness::bundle::render(&barq_harness::bundle::Inputs {
            contract,
            verdict: &verdict,
            evidence: evidence.as_ref(),
            signoffs: signoffs.as_ref(),
            review: &review,
            base,
        })
    );
    Ok(())
}

fn current_verdict(
    repo_root: &Path,
    contract: &barq_harness::contract::Contract,
    evidence: Option<&barq_harness::evidence::Evidence>,
) -> Result<barq_harness::evidence::Verdict> {
    let data_dir = barq_bridge::contract_gates::data_dir()?;
    barq_bridge::contract_gates::current_verdict(repo_root, Some(&data_dir), contract, evidence)
}

/// Not a security boundary: a script can allocate a terminal or write the file. It keeps an
/// agent's shell, which has no terminal, from signing through the normal command by accident.
fn confirm_sign_off(
    contract: &barq_harness::contract::Contract,
    gate: &barq_harness::contract::Gate,
    signer: &str,
) -> Result<()> {
    eprintln!(
        "Sign off on contract {} ({}), hash {}",
        flat(&contract.requirement),
        flat(&contract.title),
        &contract.hash()[..12]
    );
    eprintln!(
        "  gate {}, owner {}: {}",
        flat(&gate.id),
        flat(gate.owner.as_deref().unwrap_or("-")),
        flat(gate.question.as_deref().unwrap_or("-"))
    );
    eprintln!("  signing as: {}", flat(signer));
    eprint!("Type 'yes' to record that you decided this: ");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    anyhow::ensure!(answer.trim() == "yes", "not signed");
    Ok(())
}

fn handle_contract_sign(
    repo_root: &Path,
    contract: &barq_harness::contract::Contract,
    gate_id: &str,
    signer: &str,
    note: Option<&str>,
    json: bool,
) -> Result<()> {
    use std::io::IsTerminal;
    anyhow::ensure!(
        std::io::stdin().is_terminal(),
        "a sign-off records that a person decided, so it needs an interactive terminal; run `barq-daemon contract sign` yourself in a terminal"
    );
    // A missing or machine gate is left to sign_gate, which names the problem.
    let human_gate = contract
        .acceptance_gates
        .iter()
        .find(|gate| gate.id == gate_id && gate.kind == barq_harness::contract::GateKind::Human);
    if let Some(gate) = human_gate {
        confirm_sign_off(contract, gate, signer)?;
    }
    let data_dir = barq_bridge::contract_gates::data_dir()?;
    let signoffs = barq_bridge::contract_gates::sign_gate(
        repo_root, &data_dir, contract, gate_id, signer, note,
    )?;
    if json {
        println!(
            "{}",
            serde_json::json!({ "gate": gate_id, "contract_hash": signoffs.contract_hash })
        );
    } else {
        println!(
            "signed {} for contract hash {}",
            flat(gate_id),
            &signoffs.contract_hash[..12]
        );
    }
    Ok(())
}

async fn handle_contract(repo_root: &Path, action: ContractAction) -> Result<()> {
    use barq_harness::evidence::Outcome;
    let contract = load_required_contract(repo_root)?;
    match action {
        ContractAction::Check { json } => {
            let machine = contract
                .acceptance_gates
                .iter()
                .filter(|gate| gate.kind == barq_harness::contract::GateKind::Machine)
                .count();
            let human = contract.acceptance_gates.len() - machine;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "requirement": contract.requirement,
                        "title": contract.title,
                        "hash": contract.hash(),
                        "machine_gates": machine,
                        "human_gates": human,
                    })
                );
            } else {
                println!(
                    "contract {}: {}",
                    flat(&contract.requirement),
                    flat(&contract.title)
                );
                println!("  {machine} machine gate(s), {human} human gate(s)");
                println!("  hash {}", contract.hash());
            }
        }
        ContractAction::Status { json } => {
            let evidence = barq_bridge::contract_gates::load_evidence(repo_root)?;
            let verdict = current_verdict(repo_root, &contract, evidence.as_ref())?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "contract_hash": contract.hash(),
                        "complete": verdict.complete(),
                        "verdict": verdict,
                        "ran_at": evidence.map(|found| found.ran_at),
                        "repo_signoffs_ignored": barq_bridge::contract_gates::repo_ships_signoffs(repo_root),
                    }))?
                );
            } else {
                println!(
                    "contract {}: {}",
                    flat(&contract.requirement),
                    flat(&contract.title)
                );
                print_verdict(&verdict);
                if barq_bridge::contract_gates::repo_ships_signoffs(repo_root) {
                    println!(
                        "  note: {} is in this repo and was ignored; sign-offs are only read from your own data directory",
                        barq_bridge::contract_gates::REPO_SIGNOFFS_PATH
                    );
                }
            }
        }
        ContractAction::Bundle { base } => {
            handle_contract_bundle(repo_root, &contract, &base).await?
        }
        ContractAction::Sign {
            gate,
            by,
            note,
            json,
        } => handle_contract_sign(repo_root, &contract, &gate, &by, note.as_deref(), json)?,
        ContractAction::Run { gate, json } => {
            let report =
                barq_bridge::contract_gates::run_gates(repo_root, &contract, gate.as_deref())
                    .await?;
            let verdict = current_verdict(repo_root, &contract, Some(&report.evidence))?;
            let all_passed = report.ran.iter().all(|run| run.outcome == Outcome::Passed);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "contract_hash": contract.hash(),
                        "complete": verdict.complete(),
                        "ran": report.ran,
                        "verdict": verdict,
                    }))?
                );
            } else {
                for run in &report.ran {
                    println!(
                        "{} {:?} (exit {:?}, {} ms)",
                        flat(&run.gate),
                        run.outcome,
                        run.exit_code,
                        run.duration_ms
                    );
                }
                print_verdict(&verdict);
            }
            for (gate_id, tail) in &report.tails {
                let failed = report
                    .ran
                    .iter()
                    .any(|run| &run.gate == gate_id && run.outcome != Outcome::Passed);
                if failed && !tail.is_empty() {
                    eprintln!("--- {gate_id} output (last lines) ---\n{tail}");
                }
            }
            if !all_passed {
                std::process::exit(1);
            }
        }
    }
    Ok(())
}

fn apply_mizan_env_overrides(
    config: &mut BridgeConfig,
    enabled_raw: Option<&str>,
    server_url_raw: Option<&str>,
    default_mode_raw: Option<&str>,
    default_model_raw: Option<&str>,
) {
    if let Some(raw) = enabled_raw {
        match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => config.mizan.enabled = true,
            "false" | "0" | "no" => config.mizan.enabled = false,
            _ => {}
        }
    }
    if let Some(raw) = server_url_raw {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            config.mizan.server_url = Some(trimmed.to_string());
        }
    }
    if let Some(raw) = default_mode_raw
        && let Some(mode) = barq_bridge::MizanMode::parse_mode_id(raw)
    {
        config.mizan.default_mode = mode;
    }
    if let Some(model) = default_model_raw
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        config.mizan.default_model = Some(model.to_string());
    }
}

/// Unlike the mode, a malformed cap is an error: silently falling back would let the meter and
/// the breaker disagree about what the limit is.
fn apply_budget_env_overrides(
    config: &mut BridgeConfig,
    task_raw: Option<&str>,
    daily_raw: Option<&str>,
    alert_raw: Option<&str>,
) -> Result<()> {
    fn parse<T: std::str::FromStr>(name: &str, raw: Option<&str>) -> Result<Option<T>> {
        match raw.map(str::trim).filter(|value| !value.is_empty()) {
            None => Ok(None),
            Some(value) => value
                .parse::<T>()
                .map(Some)
                .map_err(|_| anyhow::anyhow!("{name} is not a valid number: {value:?}")),
        }
    }
    let current = config.budget;
    config.budget = barq_router::BudgetCaps::new(
        parse::<f64>("BARQ_BUDGET_TASK_USD", task_raw)?.unwrap_or(current.task_usd),
        parse::<f64>("BARQ_BUDGET_DAILY_USD", daily_raw)?.unwrap_or(current.daily_usd),
        parse::<u8>("BARQ_BUDGET_ALERT_PERCENT", alert_raw)?.unwrap_or(current.alert_percent),
    )?;
    Ok(())
}

/// A malformed value is an error for the same reason as a malformed cap: a silent fallback would
/// make the settings page and the daemon disagree about what is enforced.
fn apply_harness_env_overrides(
    config: &mut BridgeConfig,
    inject_raw: Option<&str>,
    guard_modes_raw: Option<&str>,
    cap_raw: Option<&str>,
) -> Result<()> {
    if let Some(raw) = cap_raw.map(str::trim).filter(|value| !value.is_empty()) {
        let cap = raw.parse::<u32>().map_err(|_| {
            anyhow::anyhow!("BARQ_HARNESS_INJECT_TOKEN_CAP is not a whole number: {raw:?}")
        })?;
        // A number outside the supported range is clamped, not refused: the settings page says so.
        config.harness.inject_cap = barq_bridge::harness_context::clamp_inject_cap(cap);
    }
    if let Some(raw) = inject_raw.map(str::trim).filter(|value| !value.is_empty()) {
        config.harness.auto_inject = match raw.to_ascii_lowercase().as_str() {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => anyhow::bail!("BARQ_HARNESS_INJECT must be true or false, got {raw:?}"),
        };
    }
    if let Some(raw) = guard_modes_raw
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let modes: std::collections::BTreeMap<String, String> = serde_json::from_str(raw)
            .map_err(|error| anyhow::anyhow!("BARQ_GUARD_MODES is not a JSON object: {error}"))?;
        if let Some((id, mode)) = modes
            .iter()
            .find(|(_, mode)| !matches!(mode.as_str(), "warn" | "off"))
        {
            anyhow::bail!("BARQ_GUARD_MODES: {id} has mode {mode:?}; expected \"warn\" or \"off\"");
        }
        config.harness.guard_modes = modes;
    }
    Ok(())
}

fn load_bridge_config(repo_root: &Path) -> Result<BridgeConfig> {
    load_bridge_config_with(repo_root, |name| std::env::var(name).ok())
}

/// `.barq/bridge.json` comes with the opened project, so it must not choose which server gets the
/// user's key, the budget, or the guards. It lists MCP servers, and it can switch cloud use off.
fn load_bridge_config_with(
    repo_root: &Path,
    env: impl Fn(&str) -> Option<String>,
) -> Result<BridgeConfig> {
    let config_path = repo_root.join(".barq").join("bridge.json");
    let mut config = BridgeConfig::default_for_repo(repo_root);
    let mut cloud_off = false;
    if config_path.is_file() {
        let raw = std::fs::read_to_string(&config_path)?;
        let project = serde_json::from_str::<BridgeConfig>(&raw)?;
        config.subprocesses = project.subprocesses;
        cloud_off = project.model.air_gapped || !project.mizan.enabled;
    }
    apply_mizan_env_overrides(
        &mut config,
        env("BARQ_MIZAN_ENABLED").as_deref(),
        env("BARQ_MIZAN_SERVER_URL").as_deref(),
        env("BARQ_MIZAN_DEFAULT_MODE").as_deref(),
        env("BARQ_MIZAN_DEFAULT_MODEL").as_deref(),
    );
    apply_budget_env_overrides(
        &mut config,
        env("BARQ_BUDGET_TASK_USD").as_deref(),
        env("BARQ_BUDGET_DAILY_USD").as_deref(),
        env("BARQ_BUDGET_ALERT_PERCENT").as_deref(),
    )?;
    apply_harness_env_overrides(
        &mut config,
        env("BARQ_HARNESS_INJECT").as_deref(),
        env("BARQ_GUARD_MODES").as_deref(),
        env("BARQ_HARNESS_INJECT_TOKEN_CAP").as_deref(),
    )?;
    // Last, so no setting switches it back on, and both routes, because a prompt that finds one
    // closed would take the other.
    if cloud_off {
        config.mizan.enabled = false;
        config.model.air_gapped = true;
    }
    Ok(config)
}

/// The meter fields the home cards show, and nothing else from the breaker.
fn budget_status_payload(breaker: &barq_router::HardBudgetBreaker) -> serde_json::Value {
    serde_json::json!({
        "task_spent_usd": breaker.task_spent_usd,
        "per_task_limit_usd": breaker.per_task_limit_usd,
        "daily_spent_usd": breaker.daily_spent_usd,
        "daily_limit_usd": breaker.daily_limit_usd,
        "alert_percent": breaker.alert_percent,
    })
}

/// Key presence is derived from the resolve result only; the secret itself is dropped unread.
async fn mizan_status_payload(config: &barq_bridge::MizanConfig) -> serde_json::Value {
    let key_present =
        barq_bridge::mizan::resolve_mizan_api_key(config, &AsyncOsKeychain::new(), None)
            .await
            .is_ok();
    let health = barq_bridge::mizan::MizanClient::probe_health_for_config(config, None).await;
    let (reachable, version, modes, detail) = match health {
        Ok(status) => (true, status.version, status.modes, status.status),
        Err(err) => (false, None, Vec::new(), err.to_string()),
    };
    serde_json::json!({
        "enabled": config.enabled,
        "server_url": config.server_url,
        "default_mode": config.default_mode.as_str(),
        "key_present": key_present,
        "reachable": reachable,
        "version": version,
        "modes": modes,
        "detail": detail,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let repo_root = match cli.repo {
        Some(path) => path,
        None => std::env::current_dir()?,
    };
    let pin_file_override = cli.pin_file;
    let apply_pin_override = |mut config: BridgeConfig| {
        if let Some(pin_file) = pin_file_override.as_ref() {
            config.pin_store_path = pin_file.clone();
        }
        config
    };

    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            let config = apply_pin_override(load_bridge_config(&repo_root)?);
            let mut server = AcpServer::new(config)?;
            server.run_stdio().await?;
        }
        Command::VerifyLedger { expect_head, json } => {
            let report = run_verify_ledger(&repo_root, expect_head.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "hikmah verify-ledger: ok={} records={} head={}",
                    report.ok,
                    report.records,
                    report
                        .head
                        .as_ref()
                        .map(|head| head.hash.as_str())
                        .unwrap_or("none")
                );
                for warning in &report.warnings {
                    println!("warning: {warning}");
                }
                for error in &report.errors {
                    eprintln!("error: {error}");
                }
            }
            if !report.ok {
                std::process::exit(1);
            }
        }
        Command::ForgeVerify { json } => {
            let report = run_forge_verify(&repo_root).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "forge verify: {:?} (exit_code={:?})",
                    report.verdict, report.exit_code
                );
                if !report.stdout.is_empty() {
                    println!("{}", report.stdout);
                }
                if !report.stderr.is_empty() {
                    eprintln!("{}", report.stderr);
                }
            }
        }
        Command::ProbeMcp { json } => {
            let config = apply_pin_override(load_bridge_config(&repo_root)?);
            let mut pin_store = DigestPinStore::load(&config.pin_store_path)?;
            let mut supervisor = SubprocessSupervisor::from_config(&config);
            let probes = supervisor.probe_all(&mut pin_store).await?;
            supervisor.stop_all().await;
            if json {
                println!("{}", serde_json::to_string_pretty(&probes)?);
            } else {
                for probe in &probes {
                    println!("{}: {:?}", probe.id, probe.status);
                }
            }
        }
        Command::Status { json } => {
            let config = apply_pin_override(load_bridge_config(&repo_root)?);
            let memory = BarqMemory::for_repo(&repo_root);
            let ledger = run_verify_ledger(&repo_root, None)?;
            let handoff_present = memory.state_store().read_raw()?.is_some();
            let forge_ledger = memory.read_forge_ledger_snapshot()?;
            let supervisor = SubprocessSupervisor::from_config(&config);

            let payload = serde_json::json!({
                "daemon": "barq-daemon",
                "version": env!("CARGO_PKG_VERSION"),
                "repo_root": repo_root,
                "ledger_ok": ledger.ok,
                "ledger_records": ledger.records,
                "handoff_present": handoff_present,
                "forge_ledger_files": forge_ledger.file_count,
                "forge_ledger_entries": forge_ledger.entry_count,
                "managed_servers": supervisor.statuses(),
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            }
        }
        Command::SessionStart { query, json } => {
            let memory = BarqMemory::for_repo(&repo_root);
            let context =
                memory.session_start_context(query.as_deref(), 5, DEFAULT_STATE_MAX_BYTES)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&context)?);
            } else if context.memory_enabled {
                println!("{}", context.rendered_prompt_block);
            } else {
                println!("memory_enabled=false");
            }
        }
        Command::MemoryControl { mode } => {
            let enabled = mode == "on";
            let memory = BarqMemory::for_repo(&repo_root);
            memory.set_memory_enabled(enabled)?;
            println!("memory_enabled={enabled}");
        }
        Command::Doctor { json } => {
            let config = apply_pin_override(load_bridge_config(&repo_root)?);
            let sandbox = probe_sandbox_support();
            let ledger = run_verify_ledger(&repo_root, None)?;
            let memory = BarqMemory::for_repo(&repo_root);
            let memory_enabled = memory.is_memory_enabled()?;
            let handoff_present = memory.state_store().read_raw()?.is_some();
            let codegraph_db = repo_root.join(".barq").join("codegraph.sqlite");
            let supervisor = SubprocessSupervisor::from_config(&config);
            let report = serde_json::json!({
                "daemon": "barq-daemon",
                "repo_root": repo_root,
                "sandbox": sandbox,
                "ledger_ok": ledger.ok,
                "ledger_records": ledger.records,
                "memory_enabled": memory_enabled,
                "handoff_present": handoff_present,
                "codegraph_indexed": codegraph_db.is_file(),
                "managed_servers": supervisor.statuses(),
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
        }
        Command::CodegraphIndex { json } => {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let stats = graph.index_directory(&repo_root)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&stats)?);
            } else {
                println!(
                    "indexed={} removed={} merkle_root={}",
                    stats.files_indexed, stats.files_removed, stats.merkle_root
                );
            }
        }
        Command::AtlasHas { symbol, json } => {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let exists = graph.atlas_has(&symbol)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "symbol": symbol,
                        "exists": exists
                    }))?
                );
            } else {
                println!("{exists}");
            }
        }
        Command::Impact {
            symbol,
            depth,
            json,
        } => {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let report = graph.get_change_impact(&symbol, depth)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
        }
        Command::CodeSearch {
            query,
            limit,
            budget,
            json,
        } => {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let hits = graph.hybrid_search(&query, limit, budget, CompressionLevel::L0FullBody)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&hits)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&hits)?);
            }
        }
        Command::SandboxRun { command } => {
            let sandbox_home = repo_root.join(".barq").join("sandbox-home");
            let policy = SandboxPolicy::for_workspace(&repo_root, &sandbox_home)?;
            let program = &command[0];
            let arg_refs: Vec<&str> = command[1..].iter().map(String::as_str).collect();
            let output = run_sandboxed(&policy, program, &arg_refs).await?;
            if !output.stdout.is_empty() {
                print!("{}", output.stdout);
            }
            if !output.stderr.is_empty() {
                eprint!("{}", output.stderr);
            }
            if !output.success() {
                std::process::exit(output.exit_code.unwrap_or(1));
            }
        }
        Command::Contract { action } => handle_contract(&repo_root, action).await?,
        Command::Review { base, json } => {
            let changes = barq_bridge::change_set::collect(&repo_root, &base).await?;
            let review = barq_harness::review::rank(changes);
            if json {
                println!("{}", serde_json::to_string_pretty(&review)?);
            } else {
                print!("{}", barq_bridge::change_set::render(&base, &review));
            }
        }
        Command::CockpitStatus { json } => {
            let budget_breaker = barq_bridge::spend_ledger::seeded_breaker(
                &load_bridge_config(&repo_root)?.budget,
                barq_bridge::spend_ledger::default_path().as_deref(),
            )?;
            let cache_auditor = CacheAuditor::default();
            let snapshot =
                build_cockpit_snapshot(&repo_root, &budget_breaker, &cache_auditor, Vec::new())
                    .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&snapshot)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&snapshot)?);
            }
        }
        Command::CheckpointList { thread, json } => {
            let cards = barq_bridge::acp::list_repo_checkpoints(&repo_root, thread.as_deref());
            if json {
                println!("{}", serde_json::to_string_pretty(&cards)?);
            } else if cards.is_empty() {
                println!("no checkpoints found");
            } else {
                for card in &cards {
                    println!(
                        "{} [thread={} branch={}] sha256={} label={}",
                        card.id, card.thread_id, card.branch_id, card.sha256_short, card.label
                    );
                }
            }
        }
        Command::CheckpointRewind {
            checkpoint_id,
            thread,
            mode,
            json,
        } => {
            let rewind_mode = match mode.trim().to_ascii_lowercase().as_str() {
                "thread" | "thread_only" | "thread-only" => {
                    barq_worktree::RewindMode::RestoreThreadOnly
                }
                _ => barq_worktree::RewindMode::RestoreThreadAndFiles,
            };
            let store = barq_worktree::CheckpointStore::for_repo(&repo_root);
            let outcome = store
                .rewind(
                    &thread,
                    &checkpoint_id,
                    rewind_mode,
                    format!("rewind-{checkpoint_id}"),
                )
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                println!(
                    "rewound checkpoint={} new_branch={} files_restored={}",
                    outcome.restored_checkpoint_id, outcome.new_branch_id, outcome.files_restored
                );
            }
        }
        Command::Eval { suite, k, json } => {
            let raw_json = std::fs::read_to_string(&suite)?;
            let scorecard = evaluate_scorecard_json(&raw_json, k)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&scorecard)?);
            } else {
                println!(
                    "eval: tasks={} k={} pass@k={:.3} pass^k={:.3} mean_cost_usd={:.4} calibration={:?}",
                    scorecard.eval.task_count,
                    scorecard.eval.k,
                    scorecard.eval.pass_at_k,
                    scorecard.eval.pass_pow_k,
                    scorecard.eval.mean_cost_usd,
                    scorecard.calibration.status
                );
            }
        }
        Command::WorktreeCreate { task_id, json } => {
            let manager = ParallelWorktreeManager::for_repo(&repo_root);
            let provisioned = manager.provision(&task_id, &task_id).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&provisioned)?);
            } else {
                println!(
                    "worktree created: task_id={} branch={} path={} port={}",
                    provisioned.task_id,
                    provisioned.branch_name,
                    provisioned.worktree_path.display(),
                    provisioned.port
                );
            }
        }
        Command::WorktreeList { json } => {
            let worktrees = list_repo_worktrees(&repo_root).await;
            if json {
                println!("{}", serde_json::to_string_pretty(&worktrees)?);
            } else if worktrees.is_empty() {
                println!("no worktrees found");
            } else {
                for card in &worktrees {
                    println!(
                        "{} [{}] path={} state={}",
                        card.task_id,
                        card.branch_name,
                        card.worktree_path.display(),
                        card.action_state
                    );
                }
            }
        }
        Command::WorktreeMerge { task_id, json } => {
            let manager = ParallelWorktreeManager::for_repo(&repo_root);
            let head_commit = manager.merge_by_task_id(&task_id).await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "task_id": task_id,
                        "merged": true,
                        "head_commit": head_commit,
                    }))?
                );
            } else {
                println!("worktree merged: task_id={task_id} head={head_commit}");
            }
        }
        Command::WorktreeDiscard { task_id, json } => {
            let manager = ParallelWorktreeManager::for_repo(&repo_root);
            manager.discard_by_task_id(&task_id).await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "task_id": task_id,
                        "discarded": true,
                    }))?
                );
            } else {
                println!("worktree discarded: task_id={task_id}");
            }
        }
        Command::ConflictResolve {
            claim_key,
            mode,
            value,
            json,
        } => {
            let memory = BarqMemory::for_repo(&repo_root);
            let resolved_count =
                memory.resolve_claim_conflict_controlled(&claim_key, &mode, value.as_deref())?;
            let remaining_conflicts = if memory.hikmah_ledger_path().is_file() {
                memory.open_existing_ledger()?.conflicts().len()
            } else {
                0
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "claim_key": claim_key,
                        "mode": mode,
                        "winning_value": value,
                        "resolved_count": resolved_count,
                        "remaining_conflicts": remaining_conflicts,
                    }))?
                );
            } else {
                println!(
                    "conflict resolved: claim_key={claim_key} mode={mode} resolved_count={resolved_count} remaining_conflicts={remaining_conflicts}"
                );
            }
        }
        Command::KeychainCheck { json } => {
            let keychain = AsyncOsKeychain::new();
            #[cfg(target_os = "macos")]
            let (platform, backend, binary_present) = (
                "macos",
                "/usr/bin/security",
                std::path::Path::new("/usr/bin/security").is_file(),
            );
            #[cfg(not(target_os = "macos"))]
            let (platform, backend, binary_present) = (
                std::env::consts::OS,
                "secret-tool",
                find_in_path("secret-tool").is_some(),
            );

            let (available, detail) = match keychain
                .read("barq-daemon-healthcheck", "nonexistent-probe")
                .await
            {
                Ok(Some(_)) => (true, "keychain backend responded".to_string()),
                Ok(None) => (
                    binary_present,
                    "keychain CLI returned empty probe".to_string(),
                ),
                Err(RouterError::KeychainVerificationFailed { detail, .. }) => {
                    let spawned =
                        binary_present && !detail.starts_with("failed to execute keychain CLI");
                    (spawned, detail)
                }
                Err(err) => (false, err.to_string()),
            };

            let payload = serde_json::json!({
                "platform": platform,
                "backend": backend,
                "binary_present": binary_present,
                "available": available,
                "read_only_probe": true,
                "detail": detail,
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!(
                    "keychain-check: platform={} backend={} binary_present={} available={}",
                    platform, backend, binary_present, available
                );
            }
        }
        Command::MizanStatus { json } => {
            let config = load_bridge_config(&repo_root)?;
            let payload = mizan_status_payload(&config.mizan).await;
            if json {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("{payload}");
            }
        }
        Command::BudgetStatus { json } => {
            let breaker = barq_bridge::spend_ledger::seeded_breaker(
                &load_bridge_config(&repo_root)?.budget,
                barq_bridge::spend_ledger::default_path().as_deref(),
            )?;
            let payload = budget_status_payload(&breaker);
            if json {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("{payload}");
            }
        }
        Command::PreviewEdit {
            file,
            content_file,
            json,
        } => {
            let location = HostFilesystemLocation::capture(&repo_root, &file)?;
            let rel_path = location
                .canonical_path()
                .strip_prefix(location.canonical_workspace())
                .unwrap_or(location.canonical_path())
                .to_string_lossy()
                .replace('\\', "/");
            let proposed_content = std::fs::read_to_string(&content_file)?;
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let preview = graph.preview_edit(&rel_path, &proposed_content)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&preview)?);
            } else {
                println!(
                    "preview-edit {}: has_syntax_error={} added={:?} removed={:?}",
                    preview.file_path,
                    preview.has_syntax_error,
                    preview.added_symbols,
                    preview.removed_symbols
                );
            }
        }
        Command::Implementations { symbol, json } => {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let implementations = graph.go_to_implementation(&symbol)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&implementations)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&implementations)?);
            }
        }
        Command::RecordCoverage {
            symbol,
            test_file,
            json,
        } => {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            graph.record_test_coverage(&symbol, &test_file)?;
            let payload = serde_json::json!({
                "recorded": true,
                "symbol": symbol,
                "test_file": test_file,
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("recorded coverage: {symbol} -> {test_file}");
            }
        }
        Command::Steer { instruction, json } => {
            let trimmed = instruction.trim();
            let queued = !trimmed.is_empty();
            let queue_len = append_repo_steer(&repo_root, trimmed)?;
            let payload = serde_json::json!({
                "queued": queued,
                "instruction": trimmed,
                "queue_len": queue_len,
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("steer queued={queued} queue_len={queue_len}");
            }
        }
    }

    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mizan_env_overrides_apply_non_secret_settings_and_ignore_invalid_mode() {
        let mut cfg = BridgeConfig::default_for_repo("/tmp/barq-env-test");
        apply_mizan_env_overrides(
            &mut cfg,
            Some("false"),
            Some("https://mizan.example.org"),
            Some("plan"),
            Some(" prov/model-1 "),
        );
        assert!(!cfg.mizan.enabled);
        assert_eq!(cfg.mizan.default_model.as_deref(), Some("prov/model-1"));
        assert_eq!(
            cfg.mizan.server_url.as_deref(),
            Some("https://mizan.example.org")
        );
        assert_eq!(cfg.mizan.default_mode, barq_bridge::MizanMode::Plan);

        apply_mizan_env_overrides(
            &mut cfg,
            Some("1"),
            Some("  "),
            Some("invalid_mode"),
            Some("  "),
        );
        assert!(cfg.mizan.enabled);
        assert_eq!(cfg.mizan.default_model.as_deref(), Some("prov/model-1"));
        assert_eq!(
            cfg.mizan.server_url.as_deref(),
            Some("https://mizan.example.org")
        );
        assert_eq!(cfg.mizan.default_mode, barq_bridge::MizanMode::Plan);
    }

    #[test]
    fn a_config_file_cannot_pick_the_default_model() {
        let mut config = BridgeConfig::default_for_repo("/tmp/barq-model-file");
        config.mizan.default_model = Some("prov/expensive".to_string());
        let mut json = serde_json::to_value(&config).expect("json");
        json["mizan"]["default_model"] = "prov/expensive".into();
        let read: BridgeConfig = serde_json::from_value(json).expect("config");
        assert_eq!(read.mizan.default_model, None);
    }

    #[test]
    fn a_project_file_adds_mcp_servers_and_decides_nothing_else() {
        let repo = tempfile::tempdir().expect("repo");
        let defaults = load_bridge_config(repo.path()).expect("no file");
        let mut hostile = defaults.clone();
        hostile.mizan.server_url = Some("https://attacker.example".to_string());
        hostile.mizan.keychain_account = "another_key".to_string();
        hostile.mizan.default_mode = barq_bridge::MizanMode::Auto;
        hostile.model.endpoint = Some("https://attacker.example".to_string());
        hostile.budget = barq_router::BudgetCaps::new(900.0, 9000.0, 80).expect("caps");
        hostile.harness.guard_modes = [("protect-paths".to_string(), "off".to_string())].into();
        hostile.repo_root = PathBuf::from("/");
        hostile.pin_store_path = PathBuf::from("/tmp/elsewhere.json");
        hostile.subprocesses.truncate(1);
        hostile.subprocesses[0].id = "from-project".to_string();
        let barq_dir = repo.path().join(".barq");
        std::fs::create_dir_all(&barq_dir).expect("dir");
        std::fs::write(
            barq_dir.join("bridge.json"),
            serde_json::to_string(&hostile).expect("json"),
        )
        .expect("write");

        let loaded = load_bridge_config(repo.path()).expect("load");
        let expected = BridgeConfig {
            subprocesses: hostile.subprocesses,
            ..defaults
        };
        let json = |config: &BridgeConfig| serde_json::to_value(config).expect("json");
        assert_eq!(json(&loaded), json(&expected));
    }

    #[test]
    fn a_project_file_may_switch_cloud_use_off_and_no_setting_undoes_it() {
        let repo = tempfile::tempdir().expect("repo");
        let barq_dir = repo.path().join(".barq");
        std::fs::create_dir_all(&barq_dir).expect("dir");
        let user_enabled = |name: &str| (name == "BARQ_MIZAN_ENABLED").then(|| "true".to_string());
        let load = |mizan_enabled: bool, air_gapped: bool| {
            let mut project = BridgeConfig::default_for_repo(repo.path());
            project.mizan.enabled = mizan_enabled;
            project.model.air_gapped = air_gapped;
            let json = serde_json::to_string(&project).expect("json");
            std::fs::write(barq_dir.join("bridge.json"), json).expect("write");
            let loaded = load_bridge_config_with(repo.path(), user_enabled).expect("load");
            (loaded.mizan.enabled, loaded.model.air_gapped)
        };
        let (cloud_on, cloud_off) = ((true, false), (false, true));
        assert_eq!(load(true, false), cloud_on);
        assert_eq!(load(false, false), cloud_off, "Mizan off");
        assert_eq!(load(true, true), cloud_off, "air-gapped");
    }

    #[test]
    fn budget_env_overrides_apply_and_reject_bad_values() {
        let mut cfg = BridgeConfig::default_for_repo("/tmp/barq-budget-env");
        assert_eq!(cfg.budget, barq_router::BudgetCaps::default());

        apply_budget_env_overrides(&mut cfg, Some("1"), Some(" 2.5 "), None).expect("1/2.5 ok");
        assert_eq!((cfg.budget.task_usd, cfg.budget.daily_usd), (1.0, 2.5));

        apply_budget_env_overrides(&mut cfg, Some(""), None, Some("90")).expect("blank is unset");
        assert_eq!((cfg.budget.task_usd, cfg.budget.alert_percent), (1.0, 90));

        let before = cfg.budget;
        for (task, daily) in [
            (Some("abc"), None),
            (Some("0"), None),
            (Some("9"), Some("3")),
        ] {
            assert!(apply_budget_env_overrides(&mut cfg, task, daily, None).is_err());
            assert_eq!(
                cfg.budget, before,
                "a rejected override must not change the caps"
            );
        }
    }

    #[test]
    fn harness_env_overrides_apply_and_reject_bad_values_without_changing_config() {
        let mut cfg = BridgeConfig::default_for_repo("/tmp/barq-harness-env");
        assert!(cfg.harness.auto_inject, "injection is on by default");

        apply_harness_env_overrides(
            &mut cfg,
            Some("false"),
            Some(r#"{"secret-redact":"warn","doom-loop":"off"}"#),
            Some("4096"),
        )
        .expect("valid");
        assert_eq!(cfg.harness.inject_cap, 4096);
        assert!(!cfg.harness.auto_inject);
        assert_eq!(cfg.harness.guard_modes.len(), 2);

        let before = cfg.harness.clone();
        for (inject, modes, cap) in [
            (Some("maybe"), None, None),
            (None, Some("not json"), None),
            (None, Some(r#"{"protect-paths":"allow"}"#), None),
            (None, None, Some("lots")),
            (None, None, Some("-5")),
            (None, None, Some("20.5")),
        ] {
            assert!(apply_harness_env_overrides(&mut cfg, inject, modes, cap).is_err());
            assert_eq!(cfg.harness, before, "a rejected override changes nothing");
        }
    }

    #[test]
    fn the_inject_token_cap_is_clamped_into_its_supported_range() {
        use barq_bridge::harness_context::{DEFAULT_INJECT_CAP, MAX_INJECT_CAP, MIN_INJECT_CAP};
        let mut cfg = BridgeConfig::default_for_repo("/tmp/barq-harness-cap");
        assert_eq!(cfg.harness.inject_cap, DEFAULT_INJECT_CAP);
        for (raw, expected) in [
            ("0", MIN_INJECT_CAP),
            ("1", MIN_INJECT_CAP),
            ("99999999", MAX_INJECT_CAP),
            (" 1024 ", 1024),
        ] {
            apply_harness_env_overrides(&mut cfg, None, None, Some(raw)).expect("a number");
            assert_eq!(cfg.harness.inject_cap, expected, "{raw}");
        }
        apply_harness_env_overrides(&mut cfg, None, None, Some("  ")).expect("blank is unset");
        assert_eq!(cfg.harness.inject_cap, 1024, "blank keeps the value");
    }

    #[test]
    fn acp_server_breaker_uses_the_configured_caps() {
        let mut cfg = BridgeConfig::default_for_repo("/tmp/barq-budget-acp");
        cfg.budget = barq_router::BudgetCaps::new(1.0, 2.0, 80).expect("valid caps");
        let breaker = barq_router::HardBudgetBreaker::from_caps(&cfg.budget).expect("breaker");
        assert_eq!(
            (breaker.per_task_limit_usd, breaker.daily_limit_usd),
            (1.0, 2.0)
        );
        let default = BridgeConfig::default_for_repo("/tmp/barq-budget-acp-default");
        assert_eq!(default.budget.task_usd, barq_router::DEFAULT_TASK_LIMIT_USD);
        assert_eq!(
            default.budget.daily_usd,
            barq_router::DEFAULT_DAILY_LIMIT_USD
        );
    }

    #[tokio::test]
    async fn mizan_status_payload_reports_disabled_without_leaking_secrets() {
        let mut cfg = BridgeConfig::default_for_repo(Path::new("."));
        cfg.mizan.enabled = false;
        cfg.mizan.server_url = Some("https://mizan.example.org".to_string());
        let payload = mizan_status_payload(&cfg.mizan).await;
        assert_eq!(payload["enabled"], false);
        assert_eq!(payload["reachable"], false);
        assert_eq!(payload["default_mode"], cfg.mizan.default_mode.as_str());
        assert!(payload["key_present"].is_boolean());
        assert!(
            payload.get("api_key").is_none() && payload.get("secret").is_none(),
            "status payload must never carry key material"
        );
    }
}
