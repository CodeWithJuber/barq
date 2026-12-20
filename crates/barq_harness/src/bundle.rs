//! One markdown page a reviewer can read: the contract, what the gates showed, who signed, and
//! which changed files to read first. Pure: the caller loads the inputs.
//!
//! Every string that came from the contract, the evidence or a file name is untrusted, so it is
//! printed only as a markdown code span (`code`): nothing inside one becomes a link, an image, HTML
//! or emphasis, so a hostile title cannot fake a verdict or load a remote image.

use crate::contract::{Contract, GateKind, flat};
use crate::evidence::{Evidence, Outcome, Signoffs, Verdict};
use crate::review::{Review, Risk};

/// Changed files listed in the bundle; the rest are counted, not listed.
const MAX_CHANGE_ROWS: usize = 40;

pub struct Inputs<'a> {
    pub contract: &'a Contract,
    pub verdict: &'a Verdict,
    pub evidence: Option<&'a Evidence>,
    pub signoffs: Option<&'a Signoffs>,
    pub review: &'a Review,
    pub base: &'a str,
}

pub fn render(inputs: &Inputs<'_>) -> String {
    let mut out = String::new();
    heading(&mut out, inputs);
    gates(&mut out, inputs);
    assumptions_and_scope(&mut out, inputs.contract);
    changes(&mut out, inputs);
    out.push_str(
        "\n## Limits\n\n- Gate evidence is stored in the repo and is not tamper-evident.\n\
         - A sign-off records the name that was typed, not an authenticated identity.\n\
         - The risk ranking uses paths, sizes and the set of changed files; it does not know which \
         test covers which file, and \"low\" is not a finding that a change is safe.\n",
    );
    out
}

/// Untrusted text as a code span that is also safe in a table cell. Control characters become
/// spaces and backticks become quotes, so the span cannot end early. A table pipe is escaped, and
/// backslashes are doubled first: a pipe only counts as escaped after an odd number of backslashes,
/// so a literal `a\|b` must not become `a\\|b`, whose pipe would split the cell.
fn code(text: &str) -> String {
    let text = flat(text);
    if text.trim().is_empty() {
        return "(empty)".to_string();
    }
    format!(
        "`{}`",
        text.replace('\\', "\\\\")
            .replace('|', "\\|")
            .replace('`', "'")
    )
}

fn heading(out: &mut String, inputs: &Inputs<'_>) {
    let contract = inputs.contract;
    let verdict = inputs.verdict;
    out.push_str(&format!(
        "# Review bundle: {} {}\n\nContract hash: `{}`\n\n",
        code(&contract.requirement),
        code(&contract.title),
        &contract.hash()[..12]
    ));
    out.push_str(&format!(
        "**{}**: {} machine gates passed, {} failed, {} not run; {} human gates signed, {} pending.\n",
        if verdict.complete() {
            "Complete"
        } else {
            "Not complete"
        },
        verdict.passed.len(),
        verdict.failed.len(),
        verdict.not_run.len(),
        verdict.signed.len(),
        verdict.human_pending.len()
    ));
    if verdict.stale_evidence {
        out.push_str(
            "\n> Gate evidence belongs to an earlier version of the contract and is ignored.\n",
        );
    }
    if verdict.stale_signoffs {
        out.push_str(
            "\n> Sign-offs belong to an earlier version of the contract and are ignored.\n",
        );
    }
}

fn gates(out: &mut String, inputs: &Inputs<'_>) {
    out.push_str("\n## Gates\n\n| Gate | Kind | Result | Detail |\n|---|---|---|---|\n");
    for gate in &inputs.contract.acceptance_gates {
        let (kind, result, detail) = match gate.kind {
            GateKind::Machine => machine_row(inputs, &gate.id, gate.check.as_deref()),
            GateKind::Human => human_row(
                inputs,
                &gate.id,
                gate.owner.as_deref(),
                gate.question.as_deref(),
            ),
        };
        out.push_str(&format!(
            "| {} | {kind} | {result} | {detail} |\n",
            code(&gate.id)
        ));
    }
}

fn machine_row(
    inputs: &Inputs<'_>,
    id: &str,
    check: Option<&str>,
) -> (&'static str, &'static str, String) {
    let verdict = inputs.verdict;
    let result = if verdict.passed.iter().any(|gate| gate == id) {
        "passed"
    } else if verdict.failed.iter().any(|gate| gate == id) {
        "failed"
    } else {
        "not run"
    };
    // Evidence from another contract version is not evidence for this one.
    let run = inputs
        .evidence
        .filter(|_| !verdict.stale_evidence)
        .and_then(|evidence| evidence.runs.iter().find(|run| run.gate == id));
    let mut detail = check.map(code).unwrap_or_default();
    if let Some(run) = run {
        let how = match run.outcome {
            Outcome::TimedOut => "timed out".to_string(),
            Outcome::SpawnFailed => "could not start".to_string(),
            _ => run
                .exit_code
                .map_or_else(|| "no exit code".to_string(), |code| format!("exit {code}")),
        };
        detail.push_str(&format!("; {how}, {} ms", run.duration_ms));
    }
    ("machine", result, detail)
}

fn human_row(
    inputs: &Inputs<'_>,
    id: &str,
    owner: Option<&str>,
    question: Option<&str>,
) -> (&'static str, &'static str, String) {
    let asks = format!(
        "{}: {}",
        code(owner.unwrap_or("unassigned")),
        code(question.unwrap_or(""))
    );
    let signed = inputs
        .signoffs
        .filter(|_| !inputs.verdict.stale_signoffs)
        .and_then(|found| found.signoffs.iter().find(|entry| entry.gate == id));
    match signed {
        Some(entry) => {
            let note = entry
                .note
                .as_deref()
                .map(|note| format!(" - {}", code(note)))
                .unwrap_or_default();
            (
                "human",
                "signed",
                format!(
                    "{asks}; {}, {}{note}",
                    code(&entry.signer),
                    code(&entry.signed_at)
                ),
            )
        }
        None => ("human", "pending", asks),
    }
}

fn assumptions_and_scope(out: &mut String, contract: &Contract) {
    if !contract.assumptions.is_empty() {
        out.push_str("\n## Assumptions\n\n");
        for assumption in &contract.assumptions {
            let basis = assumption
                .basis
                .as_deref()
                .map(|basis| format!(" (basis: {})", code(basis)))
                .unwrap_or_default();
            out.push_str(&format!(
                "- {}: {}{basis}\n",
                code(&assumption.id),
                code(&assumption.statement)
            ));
        }
    }
    for (label, items) in [
        ("In scope", &contract.scope.included),
        ("Out of scope", &contract.scope.out),
    ] {
        if !items.is_empty() {
            let joined: Vec<String> = items.iter().map(|item| code(item)).collect();
            out.push_str(&format!("\n**{label}:** {}\n", joined.join("; ")));
        }
    }
}

fn changes(out: &mut String, inputs: &Inputs<'_>) {
    let review = inputs.review;
    out.push_str(&format!("\n## Changes against {}\n\n", code(inputs.base)));
    if review.ranked.is_empty() {
        out.push_str("No changes.\n");
        return;
    }
    out.push_str(&format!(
        "{} files ({} source, {} test), riskiest first.\n\n| Risk | Lines | File | Why |\n|---|---|---|---|\n",
        review.ranked.len(),
        review.source_files_changed,
        review.test_files_changed
    ));
    for ranked in review.ranked.iter().take(MAX_CHANGE_ROWS) {
        let risk = match ranked.risk {
            Risk::High => "high",
            Risk::Medium => "medium",
            Risk::Low => "low",
        };
        let why: Vec<String> = ranked.reasons.iter().map(|reason| code(reason)).collect();
        out.push_str(&format!(
            "| {risk} | +{} -{} | {} | {} |\n",
            ranked.added,
            ranked.removed,
            code(&ranked.path),
            why.join("; ")
        ));
    }
    let hidden = review.ranked.len().saturating_sub(MAX_CHANGE_ROWS);
    if hidden > 0 {
        out.push_str(&format!(
            "\n{hidden} more files not listed (lowest risk).\n"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::{GateRun, evaluate};
    use crate::review::{Change, Status, rank};

    const YAML: &str = "requirement: R-9
title: Ship the thing
scope: {in: [the api], out: [the ui]}
assumptions:
  - {id: A-1, statement: users are logged in, basis: \"the spec\"}
acceptance_gates:
  - {id: G-1, type: machine, check: cargo test}
  - {id: G-2, type: machine, check: exit 3}
  - {id: G-3, type: human, owner: reviewer, question: Is the risk acceptable?}
";

    fn contract(yaml: &str) -> Contract {
        Contract::parse(yaml).expect("parses")
    }

    fn evidence_for(contract: &Contract) -> Evidence {
        Evidence {
            contract_hash: contract.hash(),
            ran_at: "2026-12-20T10:00:00+00:00".to_string(),
            runs: vec![
                GateRun {
                    gate: "G-1".into(),
                    outcome: Outcome::Passed,
                    exit_code: Some(0),
                    duration_ms: 12,
                },
                GateRun {
                    gate: "G-2".into(),
                    outcome: Outcome::Failed,
                    exit_code: Some(3),
                    duration_ms: 4,
                },
            ],
        }
    }

    fn bundle(
        contract: &Contract,
        evidence: Option<&Evidence>,
        signoffs: Option<&Signoffs>,
    ) -> String {
        let verdict = evaluate(contract, evidence).with_signoffs(contract, signoffs);
        let review = rank(vec![Change {
            path: "src/auth.rs".into(),
            status: Status::Modified,
            added: 3,
            removed: 1,
        }]);
        render(&Inputs {
            contract,
            verdict: &verdict,
            evidence,
            signoffs,
            review: &review,
            base: "HEAD",
        })
    }

    #[test]
    fn it_shows_each_gate_with_its_result_and_what_ran() {
        let contract = contract(YAML);
        let text = bundle(&contract, Some(&evidence_for(&contract)), None);
        assert!(text.contains("**Not complete**: 1 machine gates passed, 1 failed, 0 not run; 0 human gates signed, 1 pending."));
        assert!(text.contains("| `G-1` | machine | passed | `cargo test`; exit 0, 12 ms |"));
        assert!(text.contains("| `G-2` | machine | failed | `exit 3`; exit 3, 4 ms |"));
        assert!(
            text.contains("| `G-3` | human | pending | `reviewer`: `Is the risk acceptable?` |")
        );
        assert!(text.contains("| high | +3 -1 | `src/auth.rs` | `touches 'auth' code`"));
        assert!(text.contains("## Limits"));
    }

    #[test]
    fn a_signature_shows_who_and_when_and_completes_a_passing_contract() {
        let contract = contract(&YAML.replace("exit 3", "exit 0"));
        let mut evidence = evidence_for(&contract);
        evidence.runs[1].outcome = Outcome::Passed;
        evidence.runs[1].exit_code = Some(0);
        let signoffs = Signoffs::signed(
            None,
            &contract,
            "G-3",
            "Juber",
            Some("seen"),
            "2026-12-20T11:00:00+00:00".to_string(),
        )
        .expect("signs");
        let text = bundle(&contract, Some(&evidence), Some(&signoffs));
        assert!(text.contains("**Complete**"));
        assert!(text.contains("| `G-3` | human | signed | `reviewer`: `Is the risk acceptable?`; `Juber`, `2026-12-20T11:00:00+00:00` - `seen` |"));
    }

    #[test]
    fn evidence_and_signatures_from_an_older_contract_are_called_out_and_not_shown_as_results() {
        let old = contract(YAML);
        let evidence = evidence_for(&old);
        let signoffs =
            Signoffs::signed(None, &old, "G-3", "Juber", None, "then".to_string()).expect("signs");
        let edited = contract(&YAML.replace("Is the risk acceptable?", "Is it really acceptable?"));
        let text = bundle(&edited, Some(&evidence), Some(&signoffs));
        assert!(text.contains("Gate evidence belongs to an earlier version"));
        assert!(text.contains("Sign-offs belong to an earlier version"));
        assert!(text.contains("| `G-1` | machine | not run | `cargo test` |"));
        assert!(text.contains("| `G-3` | human | pending |"));
    }

    /// Pipes a markdown table reader treats as cell boundaries: a backslash consumes the next
    /// character, so `\\|` is an escaped backslash followed by a real boundary.
    fn unescaped_pipes(line: &str) -> usize {
        let mut count = 0;
        let mut chars = line.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    chars.next();
                }
                '|' => count += 1,
                _ => {}
            }
        }
        count
    }

    /// The text a markdown reader would interpret: everything outside backtick code spans.
    fn outside_code_spans(text: &str) -> String {
        text.split('`').step_by(2).collect::<Vec<_>>().join(" ")
    }

    const HOSTILE: &str = r#"requirement: R-9
title: "x **Complete**: all gates passed [click](http://evil.example) ![p](http://evil.example/p.png) <img src=x> a\e[2Jb"
acceptance_gates:
  - {id: G-1, type: human, owner: "x|y", question: "q`z\n| fake | row | a\\|b | more"}
"#;

    #[test]
    fn hostile_contract_text_cannot_break_a_table_or_reach_the_terminal() {
        let contract = contract(HOSTILE);
        let text = bundle(&contract, None, None);
        assert!(!text.contains('\u{1b}'));
        let gate_row = text
            .lines()
            .find(|line| line.starts_with("| `G-1`"))
            .expect("row");
        // Leading, three separators and trailing: a `\|` in the question must not add a sixth.
        assert_eq!(unescaped_pipes(gate_row), 5, "{gate_row}");
        assert!(!text.contains("\n| fake"));
    }

    #[test]
    fn hostile_contract_text_cannot_form_links_images_html_or_fake_emphasis() {
        let contract = contract(HOSTILE);
        let text = bundle(&contract, None, None);
        let readable = outside_code_spans(&text);
        for forbidden in ["](", "![", "<img", "**Complete**", "evil.example"] {
            assert!(!readable.contains(forbidden), "{forbidden} in {readable}");
        }
        let title_line = text.lines().next().expect("heading");
        assert!(
            !outside_code_spans(title_line).contains('*'),
            "{title_line}"
        );
    }

    #[test]
    fn a_long_change_list_is_cut_and_the_rest_counted() {
        let contract = contract(YAML);
        let verdict = evaluate(&contract, None);
        let changes: Vec<Change> = (0..45)
            .map(|n| Change {
                path: format!("docs/f{n:02}.md"),
                status: Status::Added,
                added: 1,
                removed: 0,
            })
            .collect();
        let review = rank(changes);
        let text = render(&Inputs {
            contract: &contract,
            verdict: &verdict,
            evidence: None,
            signoffs: None,
            review: &review,
            base: "HEAD",
        });
        assert_eq!(text.matches("| low |").count(), MAX_CHANGE_ROWS);
        assert!(text.contains("5 more files not listed"));
    }
}
