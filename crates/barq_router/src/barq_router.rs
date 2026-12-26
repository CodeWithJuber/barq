pub mod airgap;
pub mod budget;
pub mod error;
pub mod eval;
pub mod http_provider;
pub mod keychain;
pub mod local;
pub mod prompt;

pub use airgap::{
    AirGappedCycleReport, AirGappedSession, InlineEditPrediction, LocalModelProvider,
    LocalPatchProposal,
};
pub use budget::{
    BudgetCaps, DEFAULT_ALERT_PERCENT, DEFAULT_DAILY_LIMIT_USD, DEFAULT_TASK_LIMIT_USD,
    HardBudgetBreaker, ModelRoute, PreRunCostEstimate, ProviderKind, SkillCarryItem,
    SkillCarryReport, TurnUsage, WorkloadRole, audit_skill_carry, estimate_turn_cost_usd,
    route_for_role,
};
pub use error::RouterError;
pub use eval::{
    CalibrationOutcome, CalibrationScorecard, CalibrationStatus, ChurnTelemetryReport,
    DirectoryChurnMetrics, EvalSummary, EvalTaskRun, FileChurnSample,
    HIKMAH_CALIBRATION_MIN_OUTCOMES, analyze_churn_telemetry, evaluate_suite, score_calibration,
};
pub use http_provider::{
    AnthropicCompatHttpClient, ChatCompletionResponse, HttpLocalModelProvider, HttpScheme,
    InlineCompletionResponse, OpenAiCompatHttpClient, UnifiedModelRouter, build_tls_client_config,
    resolve_tls_server_name,
};
pub use keychain::{
    AsyncOsKeychain, CredentialBackend, LocalVaultFallback, VerifiedCredentialStore,
};
pub use local::{LocalBackend, LocalInferenceScheduler, ZetaPredictionConfig};
pub use prompt::{
    AssembledPrompt, CacheAuditReport, CacheAuditor, HistoryTurn, PromptAssembler, ToolIndexEntry,
    Zone1StaticPrefix, Zone2AnchoredConstraints, Zone3PrunedHistory, Zone4DynamicTail,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_assembler() -> PromptAssembler {
        PromptAssembler::new(
            Zone1StaticPrefix {
                system_rules: "Follow AGENTS.md and deterministic verification.".to_string(),
                tool_index: vec![
                    ToolIndexEntry {
                        name: "zeta_search".to_string(),
                        compact_signature: "search(query)".to_string(),
                    },
                    ToolIndexEntry {
                        name: "alpha_read".to_string(),
                        compact_signature: "read(path)".to_string(),
                    },
                ],
                repo_map: "crates/barq_bridge, crates/barq_memory, crates/barq_router".to_string(),
            },
            Zone2AnchoredConstraints {
                hikmah_constraints: vec![
                    "Never self-verify model claims".to_string(),
                    "Keep secrets out of ledger".to_string(),
                ],
                handoff_state_md: Some("Goal: Sprint 2 router".to_string()),
                active_spec: Some("specs/sprint-2-harness.md".to_string()),
            },
        )
    }

    #[test]
    fn thirty_turn_session_exceeds_eighty_percent_cache_hit_and_preserves_zone2() {
        let assembler = sample_assembler();
        let mut auditor = CacheAuditor::default();
        let mut history = Zone3PrunedHistory::new(Vec::new());

        for turn_idx in 0..30 {
            history.turns.push(HistoryTurn {
                role: "assistant".to_string(),
                content: format!("Turn {turn_idx} step"),
                tool_stdout: Some("x".repeat(400)),
                tool_verified: true,
            });
            let tail = Zone4DynamicTail {
                user_prompt: format!("Continue task {turn_idx}"),
                timestamp: format!("2026-12-13T10:{turn_idx:02}:00Z"),
            };
            let assembled = assembler.assemble(&mut history, 120, &tail);
            assert!(
                assembled
                    .zone2_text
                    .contains("Never self-verify model claims")
            );
            assert!(assembled.zone2_text.contains("specs/sprint-2-harness.md"));
            auditor.record_turn(&assembled);
        }

        let report = auditor.report();
        assert_eq!(report.total_turns, 30);
        assert_eq!(report.cache_hits, 29);
        assert!(
            report.hit_ratio >= 0.80,
            "expected >= 80% cache hit ratio, got {}",
            report.hit_ratio
        );
        assert!(report.cache_busting_turns.is_empty());
        assert!(history.cleared_tool_outputs > 0 || history.dropped_turns > 0);

        // Mutating Zone 1 must be flagged explicitly as a cache-busting turn.
        let mut busted_assembler = assembler;
        busted_assembler
            .zone1
            .repo_map
            .push_str(", crates/new_crate");
        let tail = Zone4DynamicTail::now("After mutation");
        let busted = busted_assembler.assemble(&mut history, 120, &tail);
        let hit = auditor.record_turn(&busted);
        assert!(!hit);
        assert_eq!(auditor.report().cache_busting_turns, vec![31]);
    }

    #[test]
    fn hard_budget_breaker_stops_before_next_dispatch_and_meters_thinking_tokens() {
        let mut breaker = HardBudgetBreaker::new(0.05, 1.00).expect("valid budget");

        let usage = TurnUsage {
            stage: "mutate".to_string(),
            input_tokens: 2000,
            cached_read_tokens: 1500,
            cache_write_tokens: 0,
            output_tokens: 1000,
            thinking_tokens: 3000,
        };
        let spent = breaker.record_usage(ProviderKind::Anthropic, &usage);
        assert!(spent > 0.05);
        assert_eq!(breaker.total_thinking_tokens, 3000);

        let next_dispatch = breaker.check_before_dispatch(0.001);
        assert!(matches!(
            next_dispatch,
            Err(RouterError::BudgetExceeded { ref scope, .. }) if scope == "per_task"
        ));

        let fresh = HardBudgetBreaker::new(0.02, 1.00).expect("valid fresh budget");
        let local_est = fresh.estimate_pre_run(ProviderKind::Local, 4000, 8000, 1024);
        assert_eq!(local_est.min_usd, 0.0);
        assert_eq!(local_est.max_usd, 0.0);
        assert!(!local_est.would_exceed_cap);
        fresh
            .check_pre_run_estimate(&local_est)
            .expect("local estimate passes");

        let large_est = fresh.estimate_pre_run(ProviderKind::OpenAi, 4000, 8000, 4096);
        assert!(large_est.min_usd <= large_est.max_usd);
        assert!(large_est.would_exceed_cap);
        assert!(matches!(
            fresh.check_pre_run_estimate(&large_est),
            Err(RouterError::BudgetExceeded { ref scope, .. }) if scope == "per_task"
        ));

        let small_est = fresh.estimate_pre_run(ProviderKind::OpenAi, 200, 200, 256);
        assert!(small_est.min_usd <= small_est.max_usd);
        assert!(!small_est.would_exceed_cap);
        fresh
            .check_pre_run_estimate(&small_est)
            .expect("small estimate fits within budget");
    }

    #[test]
    fn skill_audit_and_role_routing_and_local_leases() {
        let skills = [
            ("lean-skill", "short instruction"),
            ("bloated-skill", &"word ".repeat(600)),
        ];
        let audit = audit_skill_carry(&skills, 200).expect("audit succeeds");
        assert_eq!(audit.oversized_skills, vec!["bloated-skill".to_string()]);

        let deep = route_for_role(WorkloadRole::DeepPlanning, false);
        assert!(!deep.allow_weak_retry);
        let airgapped = route_for_role(WorkloadRole::DeepPlanning, true);
        assert_eq!(airgapped.provider, ProviderKind::Local);

        let mut scheduler = LocalInferenceScheduler::new(
            LocalBackend::LlamaCpp {
                endpoint: "http://127.0.0.1:8080".to_string(),
                continuous_batching: true,
            },
            1,
        );
        scheduler.acquire_lease("qwen3-32b").expect("first lease");
        assert!(matches!(
            scheduler.acquire_lease("zeta-2.1"),
            Err(RouterError::LeaseConflict(_))
        ));
        scheduler.release_lease("qwen3-32b");
        scheduler
            .acquire_lease("zeta-2.1")
            .expect("lease after release");
    }

    struct SilentDropBackend;

    impl CredentialBackend for SilentDropBackend {
        fn write(
            &mut self,
            _service: &str,
            _account: &str,
            _secret: &str,
        ) -> Result<(), RouterError> {
            Ok(())
        }

        fn read(&self, _service: &str, _account: &str) -> Result<Option<String>, RouterError> {
            Ok(None)
        }

        fn delete(&mut self, _service: &str, _account: &str) -> Result<(), RouterError> {
            Ok(())
        }
    }

    #[test]
    fn fail_loud_keychain_detects_silent_drop_and_verifies_opt_in_vault() {
        let mut dropping_store = VerifiedCredentialStore::new(SilentDropBackend);
        let drop_res = dropping_store.store_and_verify("barq", "anthropic", "secret-val-123");
        assert!(matches!(
            drop_res,
            Err(RouterError::KeychainVerificationFailed { .. })
        ));

        let temp_dir = tempfile::TempDir::new().expect("temp dir");
        let vault = LocalVaultFallback::open(temp_dir.path().join("vault.json"), "passphrase");
        let mut verified = VerifiedCredentialStore::new(vault);
        verified
            .store_and_verify("barq", "anthropic", "secret-val-123")
            .expect("verified vault write passes readback");
        assert_eq!(
            verified.read("barq", "anthropic").expect("read secret"),
            Some("secret-val-123".to_string())
        );
    }

    #[test]
    fn eval_pass_at_k_pass_pow_k_and_hikmah_brier_ece_calibration() {
        let runs = vec![
            EvalTaskRun {
                task_id: "t1".to_string(),
                attempts: vec![true, true, true],
                cost_usd: 0.02,
            },
            EvalTaskRun {
                task_id: "t2".to_string(),
                attempts: vec![true, false, false],
                cost_usd: 0.04,
            },
        ];
        let summary = evaluate_suite("sha256-pinned-lite", &runs, 3);
        assert_eq!(summary.task_count, 2);
        assert!((summary.pass_at_k - 1.0).abs() < 1e-6);
        assert!((summary.pass_pow_k - ((1.0 + (1.0 / 27.0)) / 2.0)).abs() < 1e-6);

        let few = vec![
            CalibrationOutcome {
                predicted_prob: 0.8,
                observed: true,
            };
            10
        ];
        assert_eq!(score_calibration(&few).status, CalibrationStatus::Anecdotal);

        let mut well_calibrated = Vec::new();
        for idx in 0..60 {
            if idx % 5 == 0 {
                well_calibrated.push(CalibrationOutcome {
                    predicted_prob: 0.2,
                    observed: idx % 25 == 0,
                });
            } else {
                well_calibrated.push(CalibrationOutcome {
                    predicted_prob: 0.8,
                    observed: idx % 10 != 1,
                });
            }
        }
        let scorecard = score_calibration(&well_calibrated);
        assert_eq!(scorecard.outcome_count, 60);
        assert_eq!(scorecard.status, CalibrationStatus::Calibrated);
    }

    struct MockLocalModel;

    impl LocalModelProvider for MockLocalModel {
        fn predict_inline_edit(
            &self,
            model_id: &str,
            file_path: &str,
            prefix: &str,
        ) -> Result<InlineEditPrediction, RouterError> {
            Ok(InlineEditPrediction {
                file_path: file_path.to_string(),
                insert_text: format!("{prefix} -> bool {{ true }}"),
                confidence: 0.94,
                model_id: model_id.to_string(),
            })
        }

        fn propose_patch(
            &self,
            model_id: &str,
            file_path: &str,
            _instruction: &str,
        ) -> Result<LocalPatchProposal, RouterError> {
            Ok(LocalPatchProposal {
                file_path: file_path.to_string(),
                updated_content: "pub fn ok() -> bool { true }\n".to_string(),
                model_id: model_id.to_string(),
            })
        }
    }

    #[test]
    fn air_gapped_local_mode_completes_coding_prediction_and_verification_loop() {
        assert!(matches!(
            AirGappedSession::<MockLocalModel>::assert_local_provider(ProviderKind::Anthropic),
            Err(RouterError::AirGappedEgressDenied { .. })
        ));

        let scheduler = LocalInferenceScheduler::new(
            LocalBackend::AppleMlx {
                endpoint: "http://127.0.0.1:11434".to_string(),
            },
            1,
        );
        let mut session = AirGappedSession::new(scheduler, MockLocalModel);
        let report = session
            .run_coding_and_verify_cycle(
                "src/lib.rs",
                "pub fn ok()",
                "Implement ok() returning true",
                |patch| patch.updated_content.contains("pub fn ok() -> bool"),
            )
            .expect("air-gapped cycle succeeds");
        assert!(report.verification_passed);
        assert_eq!(report.egress_requests_attempted, 0);
        assert_eq!(report.prediction.model_id, "zeta-2.1-local");
    }

    #[test]
    fn churn_telemetry_handles_empty_input_and_directory_metrics() {
        let empty = analyze_churn_telemetry(&[], 0.30);
        assert!(empty.directories.is_empty());
        assert_eq!(empty.total_lines_added, 0);
        assert_eq!(empty.overall_churn_rate, 0.0);
        assert_eq!(empty.overall_duplication_rate, 0.0);
        assert!(empty.high_churn_directories.is_empty());

        let samples = vec![
            FileChurnSample {
                file_path: "src\\alpha.rs".to_string(),
                lines_added: 100,
                lines_deleted: 20,
                lines_moved: 50,
                duplicated_lines: 15,
                lines_churned_within_14d: 40,
            },
            FileChurnSample {
                file_path: "src/beta.rs".to_string(),
                lines_added: 100,
                lines_deleted: 10,
                lines_moved: 50,
                duplicated_lines: 5,
                lines_churned_within_14d: 20,
            },
            FileChurnSample {
                file_path: "Cargo.toml".to_string(),
                lines_added: 20,
                lines_deleted: 5,
                lines_moved: 0,
                duplicated_lines: 4,
                lines_churned_within_14d: 1,
            },
            FileChurnSample {
                file_path: "crates/zero/empty.rs".to_string(),
                lines_added: 0,
                lines_deleted: 12,
                lines_moved: 0,
                duplicated_lines: 0,
                lines_churned_within_14d: 0,
            },
        ];

        let report = analyze_churn_telemetry(&samples, 0.30);
        assert_eq!(report.total_lines_added, 220);
        assert!((report.overall_churn_rate - (61.0 / 220.0)).abs() < 1e-9);
        assert!((report.overall_duplication_rate - (24.0 / 220.0)).abs() < 1e-9);
        assert_eq!(report.high_churn_directories, vec!["src".to_string()]);

        let directory_names: Vec<&str> = report
            .directories
            .iter()
            .map(|metrics| metrics.directory.as_str())
            .collect();
        assert_eq!(directory_names, vec![".", "crates/zero", "src"]);

        let root_metrics = &report.directories[0];
        assert_eq!(root_metrics.file_count, 1);
        assert!((root_metrics.churn_rate - 0.05).abs() < 1e-9);
        assert!((root_metrics.duplication_rate - 0.20).abs() < 1e-9);
        assert_eq!(root_metrics.move_refactor_ratio, 0.0);

        let zero_metrics = &report.directories[1];
        assert_eq!(zero_metrics.file_count, 1);
        assert_eq!(zero_metrics.lines_deleted, 12);
        assert_eq!(zero_metrics.churn_rate, 0.0);
        assert_eq!(zero_metrics.duplication_rate, 0.0);
        assert_eq!(zero_metrics.move_refactor_ratio, 0.0);

        let src_metrics = &report.directories[2];
        assert_eq!(src_metrics.file_count, 2);
        assert_eq!(src_metrics.lines_added, 200);
        assert_eq!(src_metrics.lines_deleted, 30);
        assert_eq!(src_metrics.lines_moved, 100);
        assert_eq!(src_metrics.duplicated_lines, 20);
        assert_eq!(src_metrics.lines_churned_within_14d, 60);
        assert!((src_metrics.churn_rate - 0.30).abs() < 1e-9);
        assert!((src_metrics.duplication_rate - 0.10).abs() < 1e-9);
        assert!((src_metrics.move_refactor_ratio - (100.0 / 300.0)).abs() < 1e-9);

        // Zero-added directories must not trigger alerts even when threshold is 0.0.
        let zero_threshold_report = analyze_churn_telemetry(&samples, 0.0);
        assert_eq!(
            zero_threshold_report.high_churn_directories,
            vec![".".to_string(), "src".to_string()]
        );

        let move_only = analyze_churn_telemetry(
            &[FileChurnSample {
                file_path: "./refactor/moved.rs".to_string(),
                lines_added: 0,
                lines_deleted: 10,
                lines_moved: 25,
                duplicated_lines: 0,
                lines_churned_within_14d: 0,
            }],
            0.25,
        );
        assert_eq!(move_only.directories.len(), 1);
        assert_eq!(move_only.directories[0].directory, "refactor");
        assert_eq!(move_only.directories[0].churn_rate, 0.0);
        assert_eq!(move_only.directories[0].duplication_rate, 0.0);
        assert!((move_only.directories[0].move_refactor_ratio - 1.0).abs() < 1e-9);
        assert!(move_only.high_churn_directories.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn air_gapped_local_http_end_to_end_verification() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        assert!(matches!(
            AirGappedSession::<HttpLocalModelProvider>::assert_local_provider(
                ProviderKind::Anthropic
            ),
            Err(RouterError::AirGappedEgressDenied { .. })
        ));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback openai listener");
        let address = listener.local_addr().expect("listener local address");
        let endpoint = format!("http://{address}");

        let server_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept local http request");
                let mut buffer = Vec::new();
                let mut scratch = [0u8; 2048];
                let header_end = loop {
                    if let Some(position) =
                        buffer.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        break position;
                    }
                    let bytes_read = socket.read(&mut scratch).await.expect("read http headers");
                    assert!(bytes_read > 0, "unexpected EOF reading request headers");
                    buffer.extend_from_slice(&scratch[..bytes_read]);
                };

                let header_text = String::from_utf8_lossy(&buffer[..header_end]);
                let request_line = header_text.lines().next().unwrap_or_default().to_string();
                let content_length = header_text
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.trim().eq_ignore_ascii_case("content-length") {
                            value.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);

                while buffer.len() < header_end + 4 + content_length {
                    let bytes_read = socket.read(&mut scratch).await.expect("read http body");
                    assert!(bytes_read > 0, "unexpected EOF reading request body");
                    buffer.extend_from_slice(&scratch[..bytes_read]);
                }

                let request_json: serde_json::Value = serde_json::from_slice(
                    &buffer[header_end + 4..header_end + 4 + content_length],
                )
                .expect("valid json request payload");

                let response_json = if request_line.starts_with("POST /v1/completions ") {
                    let model = request_json["model"].as_str().unwrap_or("zeta-2.1-local");
                    serde_json::json!({
                        "model": model,
                        "choices": [{ "text": " -> bool { true }" }],
                        "usage": {
                            "prompt_tokens": 90,
                            "completion_tokens": 12
                        }
                    })
                } else if request_line.starts_with("POST /v1/chat/completions ") {
                    let model = request_json["model"].as_str().unwrap_or("qwen3-32b-local");
                    serde_json::json!({
                        "model": model,
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "pub fn ok() -> bool { true }\n"
                            }
                        }],
                        "usage": {
                            "prompt_tokens": 240,
                            "completion_tokens": 24
                        }
                    })
                } else {
                    panic!("unexpected request line: {request_line}");
                };

                let body = serde_json::to_vec(&response_json).expect("serialize json response");
                let response_headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket
                    .write_all(response_headers.as_bytes())
                    .await
                    .expect("write response headers");
                socket.write_all(&body).await.expect("write response body");
                socket.shutdown().await.expect("shutdown socket");
            }
        });

        let provider =
            HttpLocalModelProvider::from_endpoint(&endpoint).expect("valid loopback endpoint");
        let scheduler = LocalInferenceScheduler::new(
            LocalBackend::AppleMlx {
                endpoint: endpoint.clone(),
            },
            1,
        );
        let mut session = AirGappedSession::new(scheduler, provider);
        let report = session
            .run_coding_and_verify_cycle(
                "src/lib.rs",
                "pub fn ok()",
                "Implement ok() returning true",
                |patch| patch.updated_content.contains("pub fn ok() -> bool"),
            )
            .expect("air-gapped http coding and verify cycle succeeds");

        assert!(report.verification_passed);
        assert_eq!(report.egress_requests_attempted, 0);
        assert_eq!(report.prediction.model_id, "zeta-2.1-local");
        assert_eq!(report.patch.model_id, "qwen3-32b-local");

        server_task.await.expect("loopback server completes");
    }
    #[test]
    fn budget_defaults_are_five_task_twenty_five_daily() {
        let caps = BudgetCaps::default();
        assert_eq!(
            (caps.task_usd, caps.daily_usd, caps.alert_percent),
            (5.0, 25.0, 80)
        );
        let breaker = HardBudgetBreaker::from_caps(&caps).expect("default caps are valid");
        assert_eq!(breaker.per_task_limit_usd, DEFAULT_TASK_LIMIT_USD);
        assert_eq!(breaker.daily_limit_usd, DEFAULT_DAILY_LIMIT_USD);
    }

    #[test]
    fn budget_caps_reject_invalid_values_instead_of_clamping() {
        for (task, daily, alert) in [
            (0.0, 25.0, 80),
            (-1.0, 25.0, 80),
            (f64::NAN, 25.0, 80),
            (5.0, f64::INFINITY, 80),
            (10.0, 5.0, 80),
            (5.0, 25.0, 0),
            (5.0, 25.0, 101),
        ] {
            assert!(
                matches!(
                    BudgetCaps::new(task, daily, alert),
                    Err(RouterError::InvalidBudget(_))
                ),
                "{task}/{daily}/{alert} must be rejected"
            );
        }
        assert!(
            BudgetCaps::new(5.0, 5.0, 100).is_ok(),
            "daily == task is allowed"
        );
    }

    #[test]
    fn recorded_cost_counts_against_both_caps_and_blocks_the_next_estimate() {
        let mut breaker = HardBudgetBreaker::new(1.0, 5.0).expect("valid caps");
        let estimate = breaker.estimate_pre_run(ProviderKind::OpenAi, 4000, 0, 2048);
        assert!(breaker.check_pre_run_estimate(&estimate).is_ok());

        // Leaves less room than one more upper-bound estimate needs.
        let spent = 1.0 - estimate.max_usd / 2.0;
        breaker.record_cost(spent);
        assert_eq!(
            (breaker.task_spent_usd, breaker.daily_spent_usd),
            (spent, spent)
        );
        assert_eq!(breaker.turns_recorded, 1);

        let next = breaker.estimate_pre_run(ProviderKind::OpenAi, 4000, 0, 2048);
        assert!(breaker.check_pre_run_estimate(&next).is_err());
    }

    #[test]
    fn an_estimate_priced_at_a_models_own_rates_replaces_the_stand_in_figures() {
        let breaker = HardBudgetBreaker::new(5.0, 25.0).expect("valid caps");
        let stand_in = breaker.estimate_pre_run(ProviderKind::OpenAi, 4000, 0, 2048);
        let priced = stand_in.clone().priced_at(0.10, 0.40);

        // 1000 input tokens and 2048 output tokens at $0.10 / $0.40 per million.
        let expected_max = (1000.0 * 0.10 + 2048.0 * 0.40) / 1_000_000.0;
        assert!((priced.max_usd - expected_max).abs() < 1e-12, "{priced:?}");
        let expected_min = (1000.0 * 0.10 + 512.0 * 0.40) / 1_000_000.0;
        assert!((priced.min_usd - expected_min).abs() < 1e-12, "{priced:?}");
        assert!(priced.max_usd < stand_in.max_usd);
        assert_eq!(
            priced.estimated_input_tokens,
            stand_in.estimated_input_tokens
        );
        assert!(!priced.would_exceed_cap);
    }

    #[test]
    fn a_priced_estimate_flags_the_cap_when_the_models_price_is_what_breaks_it() {
        let breaker = HardBudgetBreaker::new(0.05, 25.0).expect("valid caps");
        let stand_in = breaker.estimate_pre_run(ProviderKind::OpenAi, 4000, 0, 2048);
        assert!(!stand_in.would_exceed_cap, "the stand-in fits under $0.05");

        let priced = stand_in.priced_at(15.0, 75.0);
        assert!(priced.would_exceed_cap, "{priced:?}");
        assert!(breaker.check_pre_run_estimate(&priced).is_err());
    }

    #[test]
    fn budget_caps_fill_unset_values_from_defaults() {
        let caps = BudgetCaps::from_optional(Some(1.0), None, None).expect("1/25 is valid");
        assert_eq!((caps.task_usd, caps.daily_usd), (1.0, 25.0));
        assert!(BudgetCaps::from_optional(Some(30.0), None, None).is_err());
    }

    #[test]
    fn budget_caps_env_pairs_use_the_names_and_formats_the_daemon_reads() {
        let caps = BudgetCaps::new(2.5, 12.0, 60).expect("valid caps");
        assert_eq!(
            caps.env_pairs(),
            [
                ("BARQ_BUDGET_TASK_USD", "2.50".to_string()),
                ("BARQ_BUDGET_DAILY_USD", "12.00".to_string()),
                ("BARQ_BUDGET_ALERT_PERCENT", "60".to_string()),
            ]
        );
    }

    #[test]
    fn shipped_default_settings_match_the_budget_constants() {
        let defaults = include_str!("../../../assets/settings/default.json");
        for (key, value) in [
            ("budget_task_usd", DEFAULT_TASK_LIMIT_USD.to_string()),
            ("budget_daily_usd", DEFAULT_DAILY_LIMIT_USD.to_string()),
            ("budget_alert_percent", DEFAULT_ALERT_PERCENT.to_string()),
        ] {
            let line = format!("\"{key}\": {value},");
            assert!(defaults.contains(&line), "default.json must contain {line}");
        }
    }
}
