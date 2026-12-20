//! Runs a requirement contract's machine gates and keeps the result as evidence.
//!
//! A gate is a shell command from `.barq/contract.yaml`, run in the repo root with the developer's
//! own permissions, exactly like typing it. It is not sandboxed on purpose (real checks need the
//! real toolchain); a contract that wants isolation says so in its `check`, for example
//! `barq-daemon sandbox-run ./tests/gate.sh`. Nothing here runs unless a person invokes it.

use anyhow::{Context, Result, bail};
use barq_harness::contract::{Contract, Gate, GateKind};
use barq_harness::evidence::{Evidence, GateRun, Outcome, Signoffs, Verdict, evaluate};
use barq_sandbox::is_secret_env_name;
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::time::timeout;

pub const EVIDENCE_PATH: &str = ".barq/evidence/contract-gates.json";
/// Where an older Barq, or a repo trying to pre-sign its own gates, would put sign-offs. Never read.
pub const REPO_SIGNOFFS_PATH: &str = ".barq/evidence/signoffs.json";
const DEFAULT_GATE_TIMEOUT_SECS: u64 = 300;
const MAX_GATE_TIMEOUT_SECS: u64 = 3600;
const MAX_EVIDENCE_BYTES: u64 = 256 * 1024;
const TAIL_LINES: usize = 20;
const TAIL_MAX_BYTES: usize = 2048;

/// What one invocation produced: the evidence to store, plus a short output tail per gate for the
/// terminal. The tails are never written to disk.
#[derive(Debug)]
pub struct GateRunReport {
    pub evidence: Evidence,
    pub ran: Vec<GateRun>,
    pub tails: Vec<(String, String)>,
}

/// Runs every machine gate of `contract`, or only `only` when given, one after another (gates may
/// share ports, databases and build directories). A human gate cannot be run.
pub async fn run_gates(
    repo_root: &Path,
    contract: &Contract,
    only: Option<&str>,
) -> Result<GateRunReport> {
    let selected = select_gates(contract, only)?;
    let mut ran = Vec::new();
    let mut tails = Vec::new();
    for gate in selected {
        let (run, tail) = run_gate(repo_root, gate).await;
        tails.push((run.gate.clone(), tail));
        ran.push(run);
    }
    let previous = load_evidence(repo_root)?;
    let evidence = Evidence::updated(
        previous,
        contract,
        chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now()).to_rfc3339(),
        ran.clone(),
    );
    save_evidence(repo_root, &evidence)?;
    Ok(GateRunReport {
        evidence,
        ran,
        tails,
    })
}

fn select_gates<'a>(contract: &'a Contract, only: Option<&str>) -> Result<Vec<&'a Gate>> {
    let machine: Vec<&Gate> = contract
        .acceptance_gates
        .iter()
        .filter(|gate| gate.kind == GateKind::Machine)
        .collect();
    let Some(wanted) = only else {
        if machine.is_empty() {
            bail!("the contract has no machine gates to run");
        }
        return Ok(machine);
    };
    if let Some(gate) = machine.iter().find(|gate| gate.id == wanted) {
        return Ok(vec![gate]);
    }
    if contract
        .acceptance_gates
        .iter()
        .any(|gate| gate.id == wanted)
    {
        bail!("gate {wanted} is a human gate; Barq cannot run it");
    }
    bail!("the contract has no gate {wanted}")
}

async fn run_gate(repo_root: &Path, gate: &Gate) -> (GateRun, String) {
    let started = Instant::now();
    let limit = Duration::from_secs(
        gate.timeout_secs
            .unwrap_or(DEFAULT_GATE_TIMEOUT_SECS)
            .min(MAX_GATE_TIMEOUT_SECS),
    );
    let (outcome, exit_code, tail) =
        match spawn_gate(repo_root, gate.check.as_deref().unwrap_or("")) {
            Err(err) => (Outcome::SpawnFailed, None, err.to_string()),
            // On timeout the future is dropped, which drops the child, and `kill_on_drop` ends the shell.
            // shortcut: only the shell is killed, not processes it started; add a process group if gates
            // start long-lived servers.
            Ok(child) => match timeout(limit, child.wait_with_output()).await {
                Err(_) => (
                    Outcome::TimedOut,
                    None,
                    format!("timed out after {}s", limit.as_secs()),
                ),
                Ok(Err(err)) => (Outcome::SpawnFailed, None, err.to_string()),
                Ok(Ok(output)) => {
                    let outcome = if output.status.success() {
                        Outcome::Passed
                    } else {
                        Outcome::Failed
                    };
                    (
                        outcome,
                        output.status.code(),
                        output_tail(&output.stdout, &output.stderr),
                    )
                }
            },
        };
    let run = GateRun {
        gate: gate.id.clone(),
        outcome,
        exit_code,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    };
    (run, tail)
}

fn spawn_gate(repo_root: &Path, check: &str) -> std::io::Result<tokio::process::Child> {
    let mut command = if cfg!(windows) {
        let mut shell = Command::new("cmd");
        shell.args(["/C", check]);
        shell
    } else {
        let mut shell = Command::new("sh");
        shell.args(["-c", check]);
        shell
    };
    for name in
        secret_env_names(std::env::vars_os().map(|(name, _)| name.to_string_lossy().into_owned()))
    {
        command.env_remove(name);
    }
    command
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

/// A gate command should not see the developer's tokens just because it was run from their shell.
fn secret_env_names(names: impl Iterator<Item = String>) -> Vec<String> {
    names.filter(|name| is_secret_env_name(name)).collect()
}

fn output_tail(stdout: &[u8], stderr: &[u8]) -> String {
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    );
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
    let mut start = tail.len().saturating_sub(TAIL_MAX_BYTES);
    while !tail.is_char_boundary(start) {
        start += 1;
    }
    tail[start..].to_string()
}

/// `Ok(None)` when no gate has been run. A file that exists but cannot be read or parsed is an
/// error: it must not quietly turn into "nothing has run".
pub fn load_evidence(repo_root: &Path) -> Result<Option<Evidence>> {
    load_record(&repo_root.join(EVIDENCE_PATH), EVIDENCE_PATH)
}

fn save_evidence(repo_root: &Path, evidence: &Evidence) -> Result<()> {
    // A repo can ship `.barq/` entries of its own, so neither directory may be a link.
    ensure_real_dir(&repo_root.join(".barq"))?;
    ensure_real_dir(&repo_root.join(".barq/evidence"))?;
    save_record(&repo_root.join(EVIDENCE_PATH), EVIDENCE_PATH, evidence)
}

/// Barq's per-user data directory. `BARQ_DATA_DIR` overrides it (tests, unusual setups).
pub fn data_dir() -> Result<PathBuf> {
    if let Some(custom) = std::env::var_os("BARQ_DATA_DIR").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(custom));
    }
    Ok(dirs::data_dir()
        .context("this system has no per-user data directory; set BARQ_DATA_DIR")?
        .join("Barq"))
}

/// Sign-offs are a person's decision, so they live with the person, not in the repo: a cloned repo
/// cannot ship its own. The file is keyed by the repo's real path, so the same contract in another
/// checkout is not signed until someone signs it there.
pub fn signoffs_file(repo_root: &Path, data_dir: &Path) -> Result<PathBuf> {
    let real = fs::canonicalize(repo_root).context("could not resolve the repo path")?;
    let digest = hex::encode(Sha256::digest(real.to_string_lossy().as_bytes()));
    Ok(data_dir
        .join("contract-signoffs")
        .join(format!("{}.json", &digest[..16])))
}

/// `Ok(None)` when nobody has signed. An unreadable file is an error, never "nobody signed".
pub fn load_signoffs(repo_root: &Path, data_dir: &Path) -> Result<Option<Signoffs>> {
    load_record(&signoffs_file(repo_root, data_dir)?, "the sign-off record")
}

/// What the evidence and the sign-offs say about `contract` right now. `evidence` is passed in
/// because `contract run` already holds fresh results. With no `data_dir` no sign-off can be found,
/// so every human gate stays pending.
pub fn current_verdict(
    repo_root: &Path,
    data_dir: Option<&Path>,
    contract: &Contract,
    evidence: Option<&Evidence>,
) -> Result<Verdict> {
    let signoffs = match data_dir {
        Some(dir) => load_signoffs(repo_root, dir)?,
        None => None,
    };
    Ok(evaluate(contract, evidence).with_signoffs(contract, signoffs.as_ref()))
}

/// True when the repo itself carries a sign-off file. It is ignored, and the caller should say so.
pub fn repo_ships_signoffs(repo_root: &Path) -> bool {
    fs::symlink_metadata(repo_root.join(REPO_SIGNOFFS_PATH)).is_ok()
}

/// Records `signer`'s decision on one human gate of `contract`. Whether a person is really
/// there (a terminal, a typed "yes") is the caller's job; this only validates and stores.
pub fn sign_gate(
    repo_root: &Path,
    data_dir: &Path,
    contract: &Contract,
    gate: &str,
    signer: &str,
    note: Option<&str>,
) -> Result<Signoffs> {
    let file = signoffs_file(repo_root, data_dir)?;
    let signed_at =
        chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now()).to_rfc3339();
    let previous = load_record(&file, "the sign-off record")?;
    let signoffs = Signoffs::signed(previous, contract, gate, signer, note, signed_at)?;
    let dir = file.parent().context("sign-off path has no parent")?;
    fs::create_dir_all(dir).context("could not create the sign-off directory")?;
    save_record(&file, "the sign-off record", &signoffs)?;
    Ok(signoffs)
}

fn load_record<T: DeserializeOwned>(path: &Path, label: &str) -> Result<Option<T>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => bail!("{label} is not a regular file"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("could not inspect {label}")),
    }
    let mut text = String::new();
    File::open(path)
        .and_then(|file| file.take(MAX_EVIDENCE_BYTES + 1).read_to_string(&mut text))
        .with_context(|| format!("could not read {label}"))?;
    if text.len() as u64 > MAX_EVIDENCE_BYTES {
        bail!("{label} is larger than {MAX_EVIDENCE_BYTES} bytes");
    }
    serde_json::from_str(&text)
        .map(Some)
        .with_context(|| format!("{label} is not valid"))
}

/// The temp file is created exclusively (`create_new` is O_EXCL, which fails on a planted symlink
/// instead of writing through it) and `rename` replaces a link at the final path rather than
/// following it. The directory must already exist.
fn save_record<T: Serialize>(path: &Path, label: &str, value: &T) -> Result<()> {
    let dir = path.parent().context("record path has no parent")?;
    let stem = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("record");
    let temp = dir.join(format!(".{stem}.{}.tmp", std::process::id()));
    // A leftover from a crashed run; removing a symlink here removes the link, not its target.
    let _ = fs::remove_file(&temp);
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .and_then(|mut file| file.write_all(&serde_json::to_vec_pretty(value)?));
    if let Err(err) = written {
        let _ = fs::remove_file(&temp);
        return Err(err).with_context(|| format!("could not write {label}"));
    }
    fs::rename(&temp, path).with_context(|| format!("could not replace {label}"))
}

fn ensure_real_dir(dir: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => bail!(
            "{} is not a real directory (links are not followed)",
            dir.display()
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(dir).with_context(|| format!("could not create {}", dir.display()))
        }
        Err(err) => Err(err).with_context(|| format!("could not inspect {}", dir.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn contract(gates: &str) -> Contract {
        Contract::parse(&format!(
            "requirement: R\ntitle: T\nacceptance_gates:\n{gates}"
        ))
        .expect("contract parses")
    }

    const PASS_FAIL_HUMAN: &str = "  - {id: G-1, type: machine, check: exit 0}\n  - {id: G-2, type: machine, check: exit 3}\n  - {id: G-3, type: human, owner: o, question: q}\n";

    #[tokio::test]
    async fn gates_run_in_order_record_their_exit_codes_and_are_saved() {
        let repo = TempDir::new().expect("repo");
        let report = run_gates(repo.path(), &contract(PASS_FAIL_HUMAN), None)
            .await
            .expect("runs");
        let summary: Vec<_> = report
            .ran
            .iter()
            .map(|run| (run.gate.as_str(), run.outcome, run.exit_code))
            .collect();
        assert_eq!(
            summary,
            [
                ("G-1", Outcome::Passed, Some(0)),
                ("G-2", Outcome::Failed, Some(3)),
            ]
        );
        let stored = load_evidence(repo.path()).expect("loads").expect("present");
        assert_eq!(stored, report.evidence);
    }

    #[tokio::test]
    async fn a_single_gate_can_be_rerun_without_losing_the_others() {
        let repo = TempDir::new().expect("repo");
        let contract = contract(PASS_FAIL_HUMAN);
        run_gates(repo.path(), &contract, None).await.expect("all");
        let report = run_gates(repo.path(), &contract, Some("G-1"))
            .await
            .expect("one");
        assert_eq!(report.ran.len(), 1);
        assert_eq!(report.evidence.runs.len(), 2);
    }

    #[tokio::test]
    async fn only_machine_gates_that_exist_can_be_selected() {
        let repo = TempDir::new().expect("repo");
        let contract = contract(PASS_FAIL_HUMAN);
        let human = run_gates(repo.path(), &contract, Some("G-3")).await;
        assert!(human.expect_err("human").to_string().contains("human gate"));
        let missing = run_gates(repo.path(), &contract, Some("G-9")).await;
        assert!(
            missing
                .expect_err("missing")
                .to_string()
                .contains("no gate G-9")
        );
        assert!(
            load_evidence(repo.path()).expect("loads").is_none(),
            "a refused selection must not write evidence"
        );
    }

    #[tokio::test]
    async fn a_gate_that_cannot_be_started_is_a_failure_not_a_pass() {
        let repo = TempDir::new().expect("repo");
        let contract = contract("  - {id: G-1, type: machine, check: exit 0}\n");
        let (run, tail) = run_gate(
            &repo.path().join("missing-dir"),
            &contract.acceptance_gates[0],
        )
        .await;
        assert_eq!(run.outcome, Outcome::SpawnFailed);
        assert_eq!(run.exit_code, None);
        assert!(!tail.is_empty(), "the reason should reach the terminal");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_gate_that_outlives_its_timeout_is_stopped_and_marked_timed_out() {
        let repo = TempDir::new().expect("repo");
        let started = Instant::now();
        let report = run_gates(
            repo.path(),
            &contract("  - {id: G-1, type: machine, check: sleep 30, timeout_secs: 1}\n"),
            None,
        )
        .await
        .expect("runs");
        assert_eq!(report.ran[0].outcome, Outcome::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_gate_runs_in_the_repo_root_and_its_output_tail_is_kept_for_the_terminal_only() {
        let repo = TempDir::new().expect("repo");
        fs::write(repo.path().join("marker.txt"), "x").expect("marker");
        let report = run_gates(
            repo.path(),
            &contract("  - {id: G-1, type: machine, check: 'test -f marker.txt && echo hello-from-gate'}\n"),
            None,
        )
        .await
        .expect("runs");
        assert_eq!(report.ran[0].outcome, Outcome::Passed);
        assert!(report.tails[0].1.contains("hello-from-gate"));
        let stored = fs::read_to_string(repo.path().join(EVIDENCE_PATH)).expect("file");
        assert!(
            !stored.contains("hello-from-gate"),
            "output must not be persisted"
        );
    }

    #[test]
    fn only_secret_looking_variables_are_withheld_from_a_gate() {
        let names = ["PATH", "HOME", "GITHUB_TOKEN", "MY_API_KEY", "CARGO_HOME"]
            .into_iter()
            .map(String::from);
        let withheld = secret_env_names(names);
        assert!(withheld.contains(&"GITHUB_TOKEN".to_string()));
        assert!(withheld.contains(&"MY_API_KEY".to_string()));
        assert!(
            !withheld.contains(&"PATH".to_string())
                && !withheld.contains(&"CARGO_HOME".to_string())
        );
    }

    #[test]
    fn the_output_tail_is_bounded_by_lines_and_bytes_on_a_char_boundary() {
        let many_lines = (0..100).map(|n| format!("line {n}\n")).collect::<String>();
        let tail = output_tail(many_lines.as_bytes(), b"");
        assert_eq!(tail.lines().count(), TAIL_LINES);
        assert!(tail.ends_with("line 99"));

        let wide = "é".repeat(TAIL_MAX_BYTES);
        assert!(output_tail(wide.as_bytes(), b"").len() <= TAIL_MAX_BYTES);
    }

    #[test]
    fn unusable_evidence_is_an_error_and_no_file_means_nothing_has_run() {
        let repo = TempDir::new().expect("repo");
        fs::create_dir_all(repo.path().join(".barq/evidence")).expect("dir");
        fs::write(repo.path().join(EVIDENCE_PATH), "{ not json").expect("write");
        assert!(load_evidence(repo.path()).is_err());
        assert!(
            load_evidence(TempDir::new().expect("empty").path())
                .expect("ok")
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn evidence_behind_a_symlink_is_refused() {
        let outside = TempDir::new().expect("outside");
        let target = outside.path().join("evidence.json");
        fs::write(&target, "{}").expect("write");
        let repo = TempDir::new().expect("repo");
        fs::create_dir_all(repo.path().join(".barq/evidence")).expect("dir");
        std::os::unix::fs::symlink(&target, repo.path().join(EVIDENCE_PATH)).expect("symlink");
        assert!(
            load_evidence(repo.path())
                .expect_err("refused")
                .to_string()
                .contains("not a regular file")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_planted_symlink_at_the_temp_path_is_not_written_through() {
        let outside = TempDir::new().expect("outside");
        let victim = outside.path().join("victim.txt");
        fs::write(&victim, "keep me").expect("victim");
        let repo = TempDir::new().expect("repo");
        let dir = repo.path().join(".barq/evidence");
        fs::create_dir_all(&dir).expect("dir");
        let temp = dir.join(format!(".contract-gates.{}.tmp", std::process::id()));
        std::os::unix::fs::symlink(&victim, &temp).expect("plant");

        run_gates(repo.path(), &contract(PASS_FAIL_HUMAN), None)
            .await
            .expect("runs");

        assert_eq!(fs::read_to_string(&victim).expect("victim"), "keep me");
        assert!(load_evidence(repo.path()).expect("loads").is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_evidence_directory_is_refused() {
        let outside = TempDir::new().expect("outside");
        let repo = TempDir::new().expect("repo");
        fs::create_dir_all(repo.path().join(".barq")).expect("dir");
        std::os::unix::fs::symlink(outside.path(), repo.path().join(".barq/evidence"))
            .expect("plant");

        let result = run_gates(repo.path(), &contract(PASS_FAIL_HUMAN), None).await;

        assert!(
            result
                .expect_err("refused")
                .to_string()
                .contains("not a real directory")
        );
        assert_eq!(fs::read_dir(outside.path()).expect("outside").count(), 0);
    }

    fn state() -> (TempDir, TempDir) {
        (
            TempDir::new().expect("repo"),
            TempDir::new().expect("state"),
        )
    }

    #[test]
    fn a_signature_is_stored_outside_the_repo_for_this_contract_and_survives_a_reload() {
        let (repo, state) = state();
        let contract = contract(PASS_FAIL_HUMAN);
        let stored = sign_gate(
            repo.path(),
            state.path(),
            &contract,
            "G-3",
            "Juber",
            Some("ok"),
        )
        .expect("signs");
        assert_eq!(
            load_signoffs(repo.path(), state.path()).expect("loads"),
            Some(stored.clone())
        );
        assert_eq!(stored.contract_hash, contract.hash());
        assert!(
            !repo.path().join(".barq").exists(),
            "nothing is written into the repo"
        );
        assert!(
            load_evidence(repo.path()).expect("loads").is_none(),
            "signing is not a gate run"
        );
    }

    #[test]
    fn the_same_contract_in_another_checkout_is_not_signed() {
        let (repo, state) = state();
        let other = TempDir::new().expect("other checkout");
        let contract = contract(PASS_FAIL_HUMAN);
        sign_gate(repo.path(), state.path(), &contract, "G-3", "Juber", None).expect("signs");
        assert!(
            load_signoffs(other.path(), state.path())
                .expect("loads")
                .is_none()
        );
    }

    #[test]
    fn a_signoff_file_shipped_inside_the_repo_is_never_read() {
        let (repo, state) = state();
        let contract = contract(PASS_FAIL_HUMAN);
        let forged = Signoffs::signed(None, &contract, "G-3", "Mallory", None, "then".to_string())
            .expect("forged");
        fs::create_dir_all(repo.path().join(".barq/evidence")).expect("dir");
        fs::write(
            repo.path().join(REPO_SIGNOFFS_PATH),
            serde_json::to_vec(&forged).expect("json"),
        )
        .expect("plant");
        assert!(repo_ships_signoffs(repo.path()));
        assert!(
            load_signoffs(repo.path(), state.path())
                .expect("loads")
                .is_none()
        );
    }

    #[test]
    fn a_refused_signature_writes_nothing() {
        let (repo, state) = state();
        let contract = contract(PASS_FAIL_HUMAN);
        for (gate, signer) in [("G-1", "me"), ("G-9", "me"), ("G-3", "  ")] {
            assert!(
                sign_gate(repo.path(), state.path(), &contract, gate, signer, None).is_err(),
                "{gate}"
            );
        }
        assert_eq!(fs::read_dir(state.path()).expect("state").count(), 0);
    }

    #[test]
    fn unreadable_signoffs_are_an_error_not_nobody_signed() {
        let (repo, state) = state();
        let file = signoffs_file(repo.path(), state.path()).expect("path");
        fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        fs::write(&file, "{ nope").expect("write");
        assert!(load_signoffs(repo.path(), state.path()).is_err());
        let blocked = sign_gate(
            repo.path(),
            state.path(),
            &contract(PASS_FAIL_HUMAN),
            "G-3",
            "me",
            None,
        );
        assert!(blocked.is_err(), "must not overwrite a file it cannot read");
    }
}
