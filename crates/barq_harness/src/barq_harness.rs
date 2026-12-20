pub mod bundle;
pub mod contract;
pub mod diagnostics;
pub mod edit_router;
pub mod error;
pub mod evidence;
pub mod loop_engine;
pub mod review;

pub use diagnostics::{
    BreakerDecision, DiagnosticSeverity, DoomLoopBreaker, LspDiagnostic, format_edit_diagnostics,
};
pub use edit_router::{
    EditIntent, EditRoute, HashlineOp, LspPosition, LspRange, LspTextEdit, apply_hashline_edits,
    apply_lsp_text_edits, line_hash, render_hashlines, select_edit_route,
};
pub use error::HarnessError;
pub use loop_engine::{
    EditPayload, EditStepReport, HarnessPhase, HarnessStateMachine, SixPhaseEditOutcome,
    VerifyOutcome,
};

#[cfg(test)]
mod tests {
    use super::*;
    use barq_router::HardBudgetBreaker;

    #[test]
    fn adaptive_edit_router_selects_expected_strategies() {
        assert_eq!(
            select_edit_route(EditIntent::SymbolRename, 10, 1200),
            EditRoute::LspRename
        );
        assert_eq!(
            select_edit_route(EditIntent::LocalizedPatch, 80, 200),
            EditRoute::Hashline
        );
        assert_eq!(
            select_edit_route(EditIntent::LargeRefactor, 450, 300),
            EditRoute::StructureAwareDiff
        );
        assert_eq!(
            select_edit_route(EditIntent::LargeRefactor, 700, 800),
            EditRoute::FastApply
        );
    }

    #[test]
    fn hashline_edits_apply_atomically_and_reject_stale_hashes() {
        let source = "fn one() {}\nfn two() {}\nfn three() {}\n";
        let line2_hash = line_hash("fn two() {}");
        let rendered = render_hashlines(source);
        assert!(rendered.contains(&format!("2:{line2_hash}|fn two() {{}}")));

        let updated = apply_hashline_edits(
            source,
            &[HashlineOp::Replace {
                line: 2,
                expected_hash: line2_hash,
                new_content: "fn two() -> i32 { 2 }".to_string(),
            }],
        )
        .expect("hashline edit succeeds");
        assert!(updated.contains("fn two() -> i32 { 2 }"));

        // Stale hash fails without mutating.
        let stale = apply_hashline_edits(
            &updated,
            &[HashlineOp::Delete {
                line: 2,
                expected_hash: "0000".to_string(),
            }],
        );
        assert!(matches!(
            stale,
            Err(HarnessError::HashMismatch { line: 2, .. })
        ));
    }

    #[test]
    fn lsp_diagnostics_cap_at_ten_lines_and_trip_on_third_strike() {
        let budget = HardBudgetBreaker::new(1.0, 5.0).expect("budget");
        let mut machine = HarnessStateMachine::new(budget);
        machine.advance(HarnessPhase::Constrain).expect("constrain");
        machine.advance(HarnessPhase::Plan).expect("plan");
        machine.advance(HarnessPhase::Mutate).expect("mutate");

        let mut many_errors = Vec::new();
        for idx in 1..=15 {
            many_errors.push(LspDiagnostic {
                file_path: "src/lib.rs".to_string(),
                line: idx,
                column: 1,
                severity: DiagnosticSeverity::Error,
                code: Some("E0308".to_string()),
                message: "mismatched types".to_string(),
            });
        }
        many_errors.push(LspDiagnostic {
            file_path: "src/other.rs".to_string(),
            line: 1,
            column: 1,
            severity: DiagnosticSeverity::Error,
            code: Some("E0425".to_string()),
            message: "unrelated file error".to_string(),
        });

        let strike1 = machine
            .record_edit_diagnostics("src/lib.rs", &many_errors)
            .expect("strike 1 returns excerpt");
        assert_eq!(strike1.diagnostics_excerpt.lines().count(), 10);
        assert!(!strike1.diagnostics_excerpt.contains("src/other.rs"));

        let strike2 = machine
            .record_edit_diagnostics("src/lib.rs", &many_errors)
            .expect("strike 2 returns excerpt");
        assert!(matches!(
            strike2.breaker,
            BreakerDecision::Recorded { strikes: 2, .. }
        ));

        let strike3 = machine.record_edit_diagnostics("src/lib.rs", &many_errors);
        assert!(matches!(
            strike3,
            Err(HarnessError::DoomLoopTripped { strikes: 3, .. })
        ));
    }

    #[test]
    fn six_phase_harness_blocks_ship_until_verify_passes() {
        let budget = HardBudgetBreaker::new(1.0, 5.0).expect("budget");
        let mut machine = HarnessStateMachine::new(budget);
        machine.advance(HarnessPhase::Constrain).expect("constrain");
        machine.advance(HarnessPhase::Plan).expect("plan");
        machine.advance(HarnessPhase::Mutate).expect("mutate");
        machine.advance(HarnessPhase::Verify).expect("verify");

        machine.record_verify_outcome(VerifyOutcome::Fail);
        assert!(matches!(
            machine.advance(HarnessPhase::Ship),
            Err(HarnessError::VerificationGateBlocked(_))
        ));

        machine.record_verify_outcome(VerifyOutcome::Pass);
        machine
            .advance(HarnessPhase::Ship)
            .expect("ship allowed on pass");
    }

    #[test]
    fn lsp_text_edits_apply_across_lines_with_utf16_and_preserve_trailing_newline() {
        let source = "pub fn old_name() -> i32 { 1 }\n// 🦀 emoji\npub fn caller() -> i32 { old_name() + old_name() }\n";
        let edits = vec![
            LspTextEdit {
                range: LspRange {
                    start: LspPosition {
                        line: 2,
                        character: 38,
                    },
                    end: LspPosition {
                        line: 2,
                        character: 46,
                    },
                },
                new_text: "renamed_fn".to_string(),
            },
            LspTextEdit {
                range: LspRange {
                    start: LspPosition {
                        line: 0,
                        character: 7,
                    },
                    end: LspPosition {
                        line: 0,
                        character: 15,
                    },
                },
                new_text: "renamed_fn".to_string(),
            },
            LspTextEdit {
                range: LspRange {
                    start: LspPosition {
                        line: 2,
                        character: 25,
                    },
                    end: LspPosition {
                        line: 2,
                        character: 33,
                    },
                },
                new_text: "renamed_fn".to_string(),
            },
            // UTF-16 column check after 🦀 (which takes 2 UTF-16 code units: "// " = 3, "🦀" = 2, " " = 1 => col 6)
            LspTextEdit {
                range: LspRange {
                    start: LspPosition {
                        line: 1,
                        character: 6,
                    },
                    end: LspPosition {
                        line: 1,
                        character: 11,
                    },
                },
                new_text: "crab".to_string(),
            },
        ];

        let updated = apply_lsp_text_edits(source, &edits).expect("lsp edits succeed");
        assert_eq!(
            updated,
            "pub fn renamed_fn() -> i32 { 1 }\n// 🦀 crab\npub fn caller() -> i32 { renamed_fn() + renamed_fn() }\n"
        );
    }

    #[test]
    fn lsp_text_edits_reject_inverted_out_of_bounds_and_overlapping_ranges() {
        let source = "fn alpha() {}\nfn beta() {}\n";

        let inverted = apply_lsp_text_edits(
            source,
            &[LspTextEdit {
                range: LspRange {
                    start: LspPosition {
                        line: 0,
                        character: 8,
                    },
                    end: LspPosition {
                        line: 0,
                        character: 3,
                    },
                },
                new_text: "x".to_string(),
            }],
        );
        assert!(matches!(
            inverted,
            Err(HarnessError::InvalidLspEditRange { .. })
        ));

        let out_of_bounds_line = apply_lsp_text_edits(
            source,
            &[LspTextEdit {
                range: LspRange {
                    start: LspPosition {
                        line: 5,
                        character: 0,
                    },
                    end: LspPosition {
                        line: 5,
                        character: 1,
                    },
                },
                new_text: "x".to_string(),
            }],
        );
        assert!(matches!(
            out_of_bounds_line,
            Err(HarnessError::LspPositionOutOfBounds { .. })
        ));

        let out_of_bounds_col = apply_lsp_text_edits(
            source,
            &[LspTextEdit {
                range: LspRange {
                    start: LspPosition {
                        line: 0,
                        character: 0,
                    },
                    end: LspPosition {
                        line: 0,
                        character: 99,
                    },
                },
                new_text: "x".to_string(),
            }],
        );
        assert!(matches!(
            out_of_bounds_col,
            Err(HarnessError::LspPositionOutOfBounds { .. })
        ));

        let overlapping = apply_lsp_text_edits(
            source,
            &[
                LspTextEdit {
                    range: LspRange {
                        start: LspPosition {
                            line: 0,
                            character: 3,
                        },
                        end: LspPosition {
                            line: 0,
                            character: 8,
                        },
                    },
                    new_text: "one".to_string(),
                },
                LspTextEdit {
                    range: LspRange {
                        start: LspPosition {
                            line: 0,
                            character: 6,
                        },
                        end: LspPosition {
                            line: 0,
                            character: 10,
                        },
                    },
                    new_text: "two".to_string(),
                },
            ],
        );
        assert!(matches!(
            overlapping,
            Err(HarnessError::OverlappingLspEdits { .. })
        ));
    }

    #[test]
    fn six_phase_cycle_happy_path_observe_to_ship() {
        let budget = HardBudgetBreaker::new(1.0, 5.0).expect("budget");
        let mut machine = HarnessStateMachine::new(budget);
        let source = "fn greet() -> &'static str {\n    \"hi\"\n}\n";
        let line2_hash = line_hash("    \"hi\"");

        let outcome = machine
            .run_edit_and_verify_cycle(
                EditIntent::LocalizedPatch,
                "src/lib.rs",
                source,
                EditPayload::Hashline(vec![HashlineOp::Replace {
                    line: 2,
                    expected_hash: line2_hash,
                    new_content: "    \"hello\"".to_string(),
                }]),
                &[],
                0.05,
                VerifyOutcome::Pass,
                true,
            )
            .expect("happy path succeeds");

        assert_eq!(outcome.route, EditRoute::Hashline);
        assert_eq!(outcome.phase, HarnessPhase::Ship);
        assert_eq!(outcome.verify_outcome, VerifyOutcome::Pass);
        assert!(outcome.diagnostics_excerpt.is_empty());
        assert!(outcome.updated_source.contains("\"hello\""));
        assert_eq!(machine.phase(), HarnessPhase::Ship);
    }

    #[test]
    fn six_phase_cycle_blocks_ship_on_verify_fail_and_retries_to_ship() {
        let budget = HardBudgetBreaker::new(1.0, 5.0).expect("budget");
        let mut machine = HarnessStateMachine::new(budget);
        let source = "fn value() -> i32 {\n    1\n}\n";
        let line2_hash = line_hash("    1");

        let blocked = machine.run_edit_and_verify_cycle(
            EditIntent::LocalizedPatch,
            "src/lib.rs",
            source,
            EditPayload::Hashline(vec![HashlineOp::Replace {
                line: 2,
                expected_hash: line2_hash,
                new_content: "    \"bad\"".to_string(),
            }]),
            &[],
            0.02,
            VerifyOutcome::Fail,
            true,
        );
        assert!(matches!(
            blocked,
            Err(HarnessError::VerificationGateBlocked(_))
        ));
        assert_eq!(machine.phase(), HarnessPhase::Verify);

        // Retry from Verify -> Mutate -> Verify(Pass) -> Ship.
        let retry_source = "fn value() -> i32 {\n    \"bad\"\n}\n";
        let retry_hash = line_hash("    \"bad\"");
        let recovered = machine
            .run_edit_and_verify_cycle(
                EditIntent::LocalizedPatch,
                "src/lib.rs",
                retry_source,
                EditPayload::Hashline(vec![HashlineOp::Replace {
                    line: 2,
                    expected_hash: retry_hash,
                    new_content: "    42".to_string(),
                }]),
                &[],
                0.02,
                VerifyOutcome::Pass,
                true,
            )
            .expect("retry succeeds");

        assert_eq!(recovered.phase, HarnessPhase::Ship);
        assert_eq!(recovered.verify_outcome, VerifyOutcome::Pass);
        assert!(recovered.updated_source.contains("    42"));
    }

    #[test]
    fn six_phase_cycle_trips_doom_loop_breaker_on_three_strikes() {
        let budget = HardBudgetBreaker::new(1.0, 5.0).expect("budget");
        let mut machine = HarnessStateMachine::new(budget);
        let source = "fn broken() -> i32 { 0 }\n";
        let lsp_edits = vec![LspTextEdit {
            range: LspRange {
                start: LspPosition {
                    line: 0,
                    character: 21,
                },
                end: LspPosition {
                    line: 0,
                    character: 22,
                },
            },
            new_text: "\"x\"".to_string(),
        }];
        let repeated_diag = vec![LspDiagnostic {
            file_path: "src/lib.rs".to_string(),
            line: 1,
            column: 22,
            severity: DiagnosticSeverity::Error,
            code: Some("E0308".to_string()),
            message: "mismatched types".to_string(),
        }];

        let first = machine
            .run_edit_and_verify_cycle(
                EditIntent::SymbolRename,
                "src/lib.rs",
                source,
                EditPayload::LspEdits(lsp_edits.clone()),
                &repeated_diag,
                0.01,
                VerifyOutcome::Fail,
                false,
            )
            .expect("strike 1 returns outcome");
        assert_eq!(first.phase, HarnessPhase::Verify);
        assert!(first.diagnostics_excerpt.contains("E0308"));

        let second = machine
            .run_edit_and_verify_cycle(
                EditIntent::SymbolRename,
                "src/lib.rs",
                source,
                EditPayload::LspEdits(lsp_edits.clone()),
                &repeated_diag,
                0.01,
                VerifyOutcome::Fail,
                false,
            )
            .expect("strike 2 returns outcome");
        assert_eq!(second.phase, HarnessPhase::Verify);

        let third = machine.run_edit_and_verify_cycle(
            EditIntent::SymbolRename,
            "src/lib.rs",
            source,
            EditPayload::LspEdits(lsp_edits),
            &repeated_diag,
            0.01,
            VerifyOutcome::Fail,
            false,
        );
        assert!(matches!(
            third,
            Err(HarnessError::DoomLoopTripped { strikes: 3, .. })
        ));
    }
}
