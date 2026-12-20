//! `barq-daemon contract`: the real binary against a throwaway repo. Gate commands are `exit N`,
//! which both `sh -c` and `cmd /C` understand, so this runs on every CI platform.

use std::fs;
use std::path::Path;
use std::process::Output;
use tempfile::TempDir;
use tokio::process::Command;

const CONTRACT: &str = "requirement: R-1
title: Demo
acceptance_gates:
  - {id: G-1, type: machine, check: exit 0}
  - {id: G-2, type: machine, check: exit 3}
  - {id: G-3, type: human, owner: reviewer, question: Is the risk acceptable?}
";

async fn daemon(repo: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_barq-daemon"))
        .arg("--repo")
        .arg(repo)
        .arg("contract")
        .args(args)
        .env("BARQ_DATA_DIR", state_dir(repo))
        // Never the developer's terminal: `sign` must see "no terminal" even under `cargo test`.
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .expect("run barq-daemon")
}

/// Per-user state (sign-offs), kept beside the repo's temp dir so tests never touch a real one.
fn state_dir(repo: &Path) -> std::path::PathBuf {
    repo.with_file_name(format!(
        "{}-state",
        repo.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("repo")
    ))
}

fn repo_with(contract: &str) -> TempDir {
    let repo = TempDir::new().expect("repo");
    fs::create_dir_all(repo.path().join(".barq")).expect("dir");
    fs::write(repo.path().join(".barq/contract.yaml"), contract).expect("write");
    repo
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "stdout is not JSON ({err}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

#[tokio::test]
async fn a_missing_contract_is_an_error_not_an_empty_success() {
    let repo = TempDir::new().expect("repo");
    let output = daemon(repo.path(), &["check"]).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no contract at"));
}

#[tokio::test]
async fn check_reports_the_gate_counts_and_rejects_an_invalid_contract() {
    let repo = repo_with(CONTRACT);
    let ok = json(&daemon(repo.path(), &["check", "--json"]).await);
    assert_eq!(
        (ok["machine_gates"].as_u64(), ok["human_gates"].as_u64()),
        (Some(2), Some(1))
    );

    let bad = repo_with("requirement: R\ntitle: T\nacceptance_gates: []\n");
    let output = daemon(bad.path(), &["check"]).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("at least one gate"));
}

#[tokio::test]
async fn run_stores_evidence_exits_nonzero_on_a_failed_gate_and_status_reads_it_back() {
    let repo = repo_with(CONTRACT);
    let before = json(&daemon(repo.path(), &["status", "--json"]).await);
    assert_eq!(
        before["verdict"]["not_run"],
        serde_json::json!(["G-1", "G-2"])
    );

    let run = daemon(repo.path(), &["run", "--json"]).await;
    assert_eq!(
        run.status.code(),
        Some(1),
        "G-2 exits 3, so the run must fail"
    );
    let report = json(&run);
    assert_eq!(report["verdict"]["passed"], serde_json::json!(["G-1"]));
    assert_eq!(report["verdict"]["failed"], serde_json::json!(["G-2"]));
    assert_eq!(report["complete"], false);

    let after = json(&daemon(repo.path(), &["status", "--json"]).await);
    assert_eq!(after["verdict"], report["verdict"]);
    assert!(after["ran_at"].is_string());
}

#[tokio::test]
async fn rerunning_only_a_passing_gate_succeeds_and_keeps_the_other_result() {
    let repo = repo_with(CONTRACT);
    daemon(repo.path(), &["run"]).await;
    let one = daemon(repo.path(), &["run", "--gate", "G-1", "--json"]).await;
    assert!(one.status.success());
    let report = json(&one);
    assert_eq!(report["ran"].as_array().map(Vec::len), Some(1));
    assert_eq!(report["verdict"]["failed"], serde_json::json!(["G-2"]));
}

#[tokio::test]
async fn editing_the_contract_makes_the_stored_evidence_stale() {
    let repo = repo_with(CONTRACT);
    daemon(repo.path(), &["run"]).await;
    fs::write(
        repo.path().join(".barq/contract.yaml"),
        CONTRACT.replace("exit 3", "exit 0"),
    )
    .expect("edit");
    let status = json(&daemon(repo.path(), &["status", "--json"]).await);
    assert_eq!(status["verdict"]["stale_evidence"], true);
    assert_eq!(
        status["verdict"]["not_run"],
        serde_json::json!(["G-1", "G-2"])
    );
}

#[tokio::test]
async fn a_human_gate_cannot_be_run_and_a_refused_run_writes_no_evidence() {
    let repo = repo_with(CONTRACT);
    let output = daemon(repo.path(), &["run", "--gate", "G-3"]).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("human gate"));
    assert!(
        !repo
            .path()
            .join(".barq/evidence/contract-gates.json")
            .exists()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_gate_does_not_inherit_the_developers_secret_looking_variables() {
    let repo = repo_with(
        "requirement: R\ntitle: T\nacceptance_gates:\n  - {id: G-1, type: machine, check: 'test -z \"$GITHUB_TOKEN\" && test -n \"$PATH\"'}\n",
    );
    let output = Command::new(env!("CARGO_BIN_EXE_barq-daemon"))
        .arg("--repo")
        .arg(repo.path())
        .args(["contract", "run", "--json"])
        .env("GITHUB_TOKEN", "do-not-leak")
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .expect("run barq-daemon");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn sign_refuses_without_an_interactive_terminal_and_writes_nothing() {
    let repo = repo_with(CONTRACT);
    let output = daemon(repo.path(), &["sign", "--gate", "G-3", "--by", "Juber"]).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("interactive terminal"));
    assert!(!state_dir(repo.path()).exists(), "nothing recorded");
    let status = json(&daemon(repo.path(), &["status", "--json"]).await);
    assert_eq!(
        status["verdict"]["human_pending"],
        serde_json::json!(["G-3"])
    );
}

#[tokio::test]
async fn status_counts_a_signature_for_this_contract_and_ignores_it_after_an_edit() {
    let repo = repo_with(CONTRACT);
    // Written the way `sign` stores it; the terminal-only command is covered by the refusal test.
    let contract = barq_harness::contract::load(repo.path())
        .expect("loads")
        .expect("present");
    barq_bridge::contract_gates::sign_gate(
        repo.path(),
        &state_dir(repo.path()),
        &contract,
        "G-3",
        "Juber",
        None,
    )
    .expect("signs");

    let signed = json(&daemon(repo.path(), &["status", "--json"]).await);
    assert_eq!(signed["verdict"]["signed"], serde_json::json!(["G-3"]));
    assert_eq!(signed["verdict"]["human_pending"], serde_json::json!([]));

    fs::write(
        repo.path().join(".barq/contract.yaml"),
        CONTRACT.replace("Is the risk acceptable?", "Is the risk really acceptable?"),
    )
    .expect("edit");
    let voided = json(&daemon(repo.path(), &["status", "--json"]).await);
    assert_eq!(voided["verdict"]["stale_signoffs"], true);
    assert_eq!(
        voided["verdict"]["human_pending"],
        serde_json::json!(["G-3"])
    );
}

#[tokio::test]
async fn a_repo_cannot_ship_its_own_human_signature() {
    let repo = repo_with(CONTRACT);
    let contract = barq_harness::contract::load(repo.path())
        .expect("loads")
        .expect("present");
    let forged = barq_harness::evidence::Signoffs::signed(
        None,
        &contract,
        "G-3",
        "Mallory",
        Some("trust me"),
        "2020-01-01T00:00:00Z".to_string(),
    )
    .expect("forged");
    fs::create_dir_all(repo.path().join(".barq/evidence")).expect("dir");
    fs::write(
        repo.path().join(".barq/evidence/signoffs.json"),
        serde_json::to_vec(&forged).expect("json"),
    )
    .expect("plant");

    let status = json(&daemon(repo.path(), &["status", "--json"]).await);
    assert_eq!(
        status["verdict"]["human_pending"],
        serde_json::json!(["G-3"])
    );
    assert_eq!(status["verdict"]["signed"], serde_json::json!([]));
    assert_eq!(status["repo_signoffs_ignored"], true);
    assert_eq!(status["complete"], false);
}
