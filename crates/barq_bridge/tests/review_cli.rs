//! `barq-daemon review`: the real binary against a throwaway git repo.

use std::fs;
use std::path::Path;
use std::process::Output;
use tempfile::TempDir;
use tokio::process::Command;

async fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .await
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A repo with one commit holding a source file, a test, an auth file and a doc.
async fn repo_with_history() -> TempDir {
    let repo = TempDir::new().expect("repo");
    for (path, body) in [
        ("src/a.rs", "fn a() {}\n"),
        ("src/auth.rs", "fn login() {}\n"),
        ("tests/a.rs", "fn t() {}\n"),
        ("README.md", "hello\n"),
    ] {
        let full = repo.path().join(path);
        fs::create_dir_all(full.parent().expect("parent")).expect("dir");
        fs::write(full, body).expect("write");
    }
    git(repo.path(), &["init", "-q"]).await;
    git(repo.path(), &["add", "."]).await;
    git(repo.path(), &["commit", "-q", "-m", "init"]).await;
    repo
}

async fn review(repo: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_barq-daemon"))
        .arg("--repo")
        .arg(repo)
        .arg("review")
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .expect("run barq-daemon")
}

fn json(output: &Output) -> serde_json::Value {
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("json")
}

fn entry<'a>(report: &'a serde_json::Value, path: &str) -> &'a serde_json::Value {
    report["ranked"]
        .as_array()
        .expect("ranked")
        .iter()
        .find(|entry| entry["path"] == path)
        .unwrap_or_else(|| panic!("{path} is not in {report}"))
}

#[tokio::test]
async fn a_clean_tree_has_no_changes() {
    let repo = repo_with_history().await;
    let report = json(&review(repo.path(), &["--json"]).await);
    assert_eq!(report["ranked"], serde_json::json!([]));
    let text = review(repo.path(), &[]).await;
    assert!(String::from_utf8_lossy(&text.stdout).contains("no changes against HEAD"));
}

#[tokio::test]
async fn modified_deleted_and_untracked_files_are_all_ranked_riskiest_first() {
    let repo = repo_with_history().await;
    fs::write(
        repo.path().join("src/auth.rs"),
        "fn login() {}\nfn logout() {}\n",
    )
    .expect("edit");
    fs::remove_file(repo.path().join("tests/a.rs")).expect("delete");
    fs::write(
        repo.path().join("src/new.rs"),
        "fn n() {}\nfn m() {}\nfn o() {}\n",
    )
    .expect("new");

    let report = json(&review(repo.path(), &["--json"]).await);
    assert_eq!(entry(&report, "src/auth.rs")["risk"], "high");
    assert_eq!(entry(&report, "tests/a.rs")["status"], "deleted");
    assert_eq!(entry(&report, "tests/a.rs")["risk"], "high");
    let new_file = entry(&report, "src/new.rs");
    assert_eq!(new_file["status"], "added");
    assert_eq!(new_file["added"], 3, "untracked files count their lines");
    assert_eq!(
        new_file["risk"], "medium",
        "no test file changed except a deleted one"
    );
    assert_eq!(report["ranked"][0]["risk"], "high");
}

#[tokio::test]
async fn a_test_change_next_to_a_source_change_clears_the_no_test_flag() {
    let repo = repo_with_history().await;
    fs::write(repo.path().join("src/a.rs"), "fn a() { 1; }\n").expect("edit src");
    fs::write(repo.path().join("tests/a.rs"), "fn t() { 1; }\n").expect("edit test");
    let report = json(&review(repo.path(), &["--json"]).await);
    assert_eq!(entry(&report, "src/a.rs")["risk"], "low");
    assert_eq!(report["test_files_changed"], 1);
}

#[tokio::test]
async fn the_base_can_be_an_earlier_commit_and_must_not_look_like_an_option() {
    let repo = repo_with_history().await;
    fs::write(repo.path().join("src/a.rs"), "fn a() { 2; }\n").expect("edit");
    git(repo.path(), &["commit", "-q", "-am", "second"]).await;

    let since_head = json(&review(repo.path(), &["--json"]).await);
    assert_eq!(since_head["ranked"], serde_json::json!([]));
    let since_first = json(&review(repo.path(), &["--json", "--base", "HEAD~1"]).await);
    assert_eq!(entry(&since_first, "src/a.rs")["status"], "modified");

    let option = review(repo.path(), &["--base=--output=/tmp/x"]).await;
    assert!(!option.status.success());
    assert!(String::from_utf8_lossy(&option.stderr).contains("must be a revision"));
}

#[tokio::test]
async fn outside_a_git_repo_it_fails_with_the_git_message() {
    let not_a_repo = TempDir::new().expect("dir");
    let output = review(not_a_repo.path(), &[]).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("git diff failed"));
}

const BUNDLE_CONTRACT: &str = "requirement: R-7
title: Tighten login
acceptance_gates:
  - {id: G-1, type: machine, check: exit 0}
  - {id: G-2, type: human, owner: reviewer, question: Is the risk acceptable?}
";

async fn contract_cmd(repo: &Path, state: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_barq-daemon"))
        .arg("--repo")
        .arg(repo)
        .arg("contract")
        .args(args)
        // Sign-offs live in the per-user data dir; never the developer's real one.
        .env("BARQ_DATA_DIR", state)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .expect("run barq-daemon")
}

#[tokio::test]
async fn the_bundle_joins_gate_evidence_with_the_ranked_changes() {
    let repo = repo_with_history().await;
    let state = TempDir::new().expect("state");
    fs::create_dir_all(repo.path().join(".barq")).expect("dir");
    fs::write(repo.path().join(".barq/contract.yaml"), BUNDLE_CONTRACT).expect("contract");
    fs::write(
        repo.path().join("src/auth.rs"),
        "fn login() {}\nfn logout() {}\n",
    )
    .expect("edit");

    let run = contract_cmd(repo.path(), state.path(), &["run"]).await;
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let output = contract_cmd(repo.path(), state.path(), &["bundle"]).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let page = String::from_utf8_lossy(&output.stdout);

    assert!(
        page.contains("# Review bundle: `R-7` `Tighten login`"),
        "{page}"
    );
    assert!(
        page.contains("**Not complete**: 1 machine gates passed"),
        "{page}"
    );
    assert!(
        page.contains("| `G-1` | machine | passed | `exit 0`; exit 0,"),
        "{page}"
    );
    assert!(
        page.contains("| `G-2` | human | pending | `reviewer`: `Is the risk acceptable?` |"),
        "{page}"
    );
    assert!(page.contains("| high | +1 -0 | `src/auth.rs` |"), "{page}");
    assert!(
        !repo.path().join("bundle.md").exists(),
        "it writes nothing itself"
    );
}

#[tokio::test]
async fn the_bundle_needs_a_git_repo_and_prints_no_partial_page() {
    let not_a_repo = TempDir::new().expect("dir");
    let state = TempDir::new().expect("state");
    fs::create_dir_all(not_a_repo.path().join(".barq")).expect("dir");
    fs::write(
        not_a_repo.path().join(".barq/contract.yaml"),
        BUNDLE_CONTRACT,
    )
    .expect("contract");
    let output = contract_cmd(not_a_repo.path(), state.path(), &["bundle"]).await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "no half-written report");
    assert!(String::from_utf8_lossy(&output.stderr).contains("git diff failed"));
}
