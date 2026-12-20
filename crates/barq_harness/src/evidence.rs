//! Gate evidence: what running a contract's machine gates produced, and what that means for "done".
//!
//! Pure data and rules. Running the gates is the bridge's job; this module only decides what a
//! set of results says about a contract. The evidence is a local record, not a signed one: it is
//! only as trustworthy as the file it is stored in.

use crate::contract::{Contract, GateKind};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Passed,
    Failed,
    TimedOut,
    /// The command could not be started at all (no shell, bad working directory).
    SpawnFailed,
}

/// Output is deliberately not stored: a failing gate's output can hold anything the command
/// printed, including secrets, and a reviewer can rerun the gate to see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRun {
    pub gate: String,
    pub outcome: Outcome,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    /// Hash of the contract these runs were made against. Runs for any other contract are stale.
    pub contract_hash: String,
    pub ran_at: String,
    pub runs: Vec<GateRun>,
}

impl Evidence {
    /// The evidence after `new_runs`. Earlier runs of other gates are kept only when they were made
    /// against this same contract, so a partial rerun cannot carry old results across an edit.
    pub fn updated(
        previous: Option<Self>,
        contract: &Contract,
        ran_at: String,
        new_runs: Vec<GateRun>,
    ) -> Self {
        let contract_hash = contract.hash();
        let mut runs = previous
            .filter(|earlier| earlier.contract_hash == contract_hash)
            .map(|earlier| earlier.runs)
            .unwrap_or_default();
        runs.retain(|kept| !new_runs.iter().any(|fresh| fresh.gate == kept.gate));
        runs.extend(new_runs);
        Self {
            contract_hash,
            ran_at,
            runs,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub passed: Vec<String>,
    pub failed: Vec<String>,
    pub not_run: Vec<String>,
    /// Human gates. Barq cannot record a sign-off yet, so these always hold the work back.
    pub human_pending: Vec<String>,
    /// Evidence existed but was made against a different contract, so none of it counts.
    pub stale_evidence: bool,
}

impl Verdict {
    pub fn machine_gates_passed(&self) -> bool {
        self.failed.is_empty() && self.not_run.is_empty()
    }

    pub fn complete(&self) -> bool {
        self.machine_gates_passed() && self.human_pending.is_empty()
    }
}

pub fn evaluate(contract: &Contract, evidence: Option<&Evidence>) -> Verdict {
    let current = contract.hash();
    let usable = evidence.filter(|found| found.contract_hash == current);
    let mut verdict = Verdict {
        stale_evidence: evidence.is_some() && usable.is_none(),
        ..Verdict::default()
    };
    for gate in &contract.acceptance_gates {
        let id = gate.id.clone();
        match gate.kind {
            GateKind::Human => verdict.human_pending.push(id),
            GateKind::Machine => {
                let latest = usable.and_then(|found| found.runs.iter().rfind(|run| run.gate == id));
                match latest.map(|run| run.outcome) {
                    Some(Outcome::Passed) => verdict.passed.push(id),
                    Some(_) => verdict.failed.push(id),
                    None => verdict.not_run.push(id),
                }
            }
        }
    }
    verdict
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contract(second_check: &str) -> Contract {
        Contract::parse(&format!(
            "requirement: R\ntitle: T\nacceptance_gates:\n  - {{id: G-1, type: machine, check: a}}\n  - {{id: G-2, type: machine, check: {second_check}}}\n  - {{id: G-3, type: human, owner: o, question: q}}\n"
        ))
        .expect("contract parses")
    }

    fn run(gate: &str, outcome: Outcome) -> GateRun {
        GateRun {
            gate: gate.to_string(),
            outcome,
            exit_code: Some(i32::from(outcome != Outcome::Passed)),
            duration_ms: 5,
        }
    }

    fn evidence_for(contract: &Contract, runs: Vec<GateRun>) -> Evidence {
        Evidence::updated(None, contract, "now".to_string(), runs)
    }

    #[test]
    fn without_evidence_nothing_has_run_and_the_work_is_not_complete() {
        let verdict = evaluate(&contract("b"), None);
        assert_eq!(verdict.not_run, ["G-1", "G-2"]);
        assert_eq!(verdict.human_pending, ["G-3"]);
        assert!(!verdict.stale_evidence && !verdict.complete());
    }

    #[test]
    fn every_non_passing_outcome_counts_as_failed() {
        let contract = contract("b");
        for bad in [Outcome::Failed, Outcome::TimedOut, Outcome::SpawnFailed] {
            let evidence = evidence_for(
                &contract,
                vec![run("G-1", Outcome::Passed), run("G-2", bad)],
            );
            let verdict = evaluate(&contract, Some(&evidence));
            assert_eq!(
                (verdict.passed, verdict.failed),
                (vec!["G-1".to_string()], vec!["G-2".to_string()])
            );
        }
    }

    #[test]
    fn all_machine_gates_passing_still_waits_for_the_human_gate() {
        let contract = contract("b");
        let evidence = evidence_for(
            &contract,
            vec![run("G-1", Outcome::Passed), run("G-2", Outcome::Passed)],
        );
        let verdict = evaluate(&contract, Some(&evidence));
        assert!(verdict.machine_gates_passed());
        assert!(
            !verdict.complete(),
            "a human gate cannot be satisfied by Barq yet"
        );
    }

    #[test]
    fn evidence_made_against_an_edited_contract_does_not_count() {
        let before = contract("b");
        let evidence = evidence_for(
            &before,
            vec![run("G-1", Outcome::Passed), run("G-2", Outcome::Passed)],
        );
        let after = contract("true");
        let verdict = evaluate(&after, Some(&evidence));
        assert!(verdict.stale_evidence);
        assert_eq!(verdict.not_run, ["G-1", "G-2"]);
        assert!(verdict.passed.is_empty());
    }

    #[test]
    fn a_partial_rerun_replaces_only_its_gate_and_never_crosses_an_edit() {
        let contract_v1 = contract("b");
        let first = evidence_for(
            &contract_v1,
            vec![run("G-1", Outcome::Passed), run("G-2", Outcome::Failed)],
        );
        let rerun = Evidence::updated(
            Some(first.clone()),
            &contract_v1,
            "later".to_string(),
            vec![run("G-2", Outcome::Passed)],
        );
        let verdict = evaluate(&contract_v1, Some(&rerun));
        assert_eq!(verdict.passed, ["G-1", "G-2"]);
        assert_eq!(rerun.runs.len(), 2);

        let contract_v2 = contract("true");
        let after_edit = Evidence::updated(
            Some(first),
            &contract_v2,
            "later".to_string(),
            vec![run("G-2", Outcome::Passed)],
        );
        assert_eq!(
            after_edit.runs.len(),
            1,
            "the old G-1 result must not carry over"
        );
        assert_eq!(evaluate(&contract_v2, Some(&after_edit)).not_run, ["G-1"]);
    }
}
