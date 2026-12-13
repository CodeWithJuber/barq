pub mod error;
pub mod graph;
pub mod lsp_client;
pub mod merkle;
pub mod parser;
pub mod search;

pub use error::CodeGraphError;
pub use graph::{CodeGraph, EditPreview, ImpactReport, IndexStats, SymbolRecord};
pub use lsp_client::{
    LspLocation, LspPosition, LspPublishedDiagnostic, LspRange, LspStdioClient,
    LspTextDocumentEdit, LspTextEdit, LspVersionedTextDocumentIdentifier, LspWorkspaceEdit,
    PublishedDiagnostics,
};
pub use merkle::{MerkleDiff, MerkleSnapshot, diff_merkle, scan_workspace_merkle};
pub use parser::{ParsedFile, SupportedLanguage, SymbolChunk, parse_source_file};
pub use search::{CompressionLevel, HybridHit};

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Instant;
    use tempfile::TempDir;

    #[test]
    fn thousand_file_repo_indexes_incrementally_and_resolves_subsecond() {
        let temp_dir = TempDir::new().expect("temp dir");
        let src_dir = temp_dir.path().join("src");
        fs::create_dir_all(&src_dir).expect("mkdir src");

        for idx in 0..1050 {
            let body = if idx == 0 {
                "pub fn core_root_fn() -> i32 { 42 }\n".to_string()
            } else if idx <= 5 {
                "pub fn caller_fn_".to_string()
                    + &idx.to_string()
                    + "() -> i32 { core_root_fn() }\n"
            } else {
                format!("pub fn worker_fn_{idx}() -> i32 {{ {idx} }}\n")
            };
            fs::write(src_dir.join(format!("mod_{idx:04}.rs")), body).expect("write rs file");
        }

        let graph = CodeGraph::open_in_memory().expect("open graph");
        let first_stats = graph
            .index_directory(temp_dir.path())
            .expect("initial index");
        assert_eq!(first_stats.files_indexed, 1050);

        // Unchanged re-scan indexes 0 files via Merkle check.
        let noop_stats = graph.index_directory(temp_dir.path()).expect("noop index");
        assert_eq!(noop_stats.files_indexed, 0);

        // Single-file modification re-indexes only 1 file.
        fs::write(
            src_dir.join("mod_0010.rs"),
            "pub fn worker_fn_10() -> i32 { core_root_fn() + 10 }\n",
        )
        .expect("modify one file");
        let inc_stats = graph
            .index_directory(temp_dir.path())
            .expect("incremental index");
        assert_eq!(inc_stats.files_indexed, 1);

        let started = Instant::now();
        assert!(graph.atlas_has("core_root_fn").expect("atlas_has"));
        let callers = graph.find_callers("core_root_fn").expect("find_callers");
        assert_eq!(callers.len(), 6);
        let impact = graph
            .get_change_impact("core_root_fn", 4)
            .expect("impact query");
        assert!(
            impact
                .affected_symbols
                .contains(&"worker_fn_10".to_string())
        );
        assert!(
            started.elapsed().as_millis() < 1000,
            "lookup took {}ms",
            started.elapsed().as_millis()
        );
    }

    #[test]
    fn atlas_has_rejects_all_nonexistent_symbols_and_impact_handles_cycles() {
        let temp_dir = TempDir::new().expect("temp dir");
        fs::write(
            temp_dir.path().join("cycle.rs"),
            "pub fn alpha_node() { beta_node(); }\n\
             pub fn beta_node() { alpha_node(); }\n\
             #[test]\n\
             fn test_cycle_path() { alpha_node(); }\n",
        )
        .expect("write cycle.rs");

        let graph = CodeGraph::open_in_memory().expect("open graph");
        graph.index_directory(temp_dir.path()).expect("index");
        graph
            .record_test_coverage("beta_node", "tests/integration_cycle.rs")
            .expect("record coverage");

        for idx in 0..50 {
            let fake = format!("hallucinated_symbol_{idx}");
            assert!(!graph.atlas_has(&fake).expect("atlas_has fake"));
        }

        let impact = graph
            .get_change_impact("alpha_node", 10)
            .expect("cyclic impact terminates");
        assert!(impact.affected_symbols.contains(&"beta_node".to_string()));
        assert!(
            impact
                .affected_tests
                .contains(&"tests/integration_cycle.rs".to_string())
        );

        let preview = graph
            .preview_edit("cycle.rs", "pub fn alpha_node( { broken syntax")
            .expect("preview edit");
        assert!(preview.has_syntax_error);
    }

    #[test]
    fn hybrid_rrf_search_and_l0_to_l3_compression_work() {
        let temp_dir = TempDir::new().expect("temp dir");
        fs::write(
            temp_dir.path().join("auth.rs"),
            "pub fn authenticate_session(user_id: &str) -> bool { !user_id.is_empty() }\n",
        )
        .expect("write auth.rs");
        fs::write(
            temp_dir.path().join("math.rs"),
            "pub fn compute_matrix_inverse() -> i32 { 0 }\n",
        )
        .expect("write math.rs");

        let graph = CodeGraph::open_in_memory().expect("open graph");
        graph.index_directory(temp_dir.path()).expect("index");

        let exact_hits = graph
            .hybrid_search("authenticate_session", 5, 400, CompressionLevel::L0FullBody)
            .expect("exact search");
        assert!(!exact_hits.is_empty());
        assert_eq!(exact_hits[0].name, "authenticate_session");

        let tight_budget_hits = graph
            .hybrid_search("authenticate session", 5, 16, CompressionLevel::L0FullBody)
            .expect("tight budget search");
        assert!(!tight_budget_hits.is_empty());
        assert_ne!(tight_budget_hits[0].level, CompressionLevel::L0FullBody);
    }

    #[test]
    fn ingest_lsp_references_feeds_change_impact_and_find_callers() {
        let temp_dir = TempDir::new().expect("temp dir");
        fs::create_dir_all(temp_dir.path().join("src")).expect("mkdir src");
        fs::write(
            temp_dir.path().join("src/target.rs"),
            "pub fn compute_token(input: &str) -> usize {\n    input.len()\n}\n",
        )
        .expect("write src/target.rs");
        // Reference via function value rather than direct call expression so tree-sitter AST
        // alone does not extract an edge before LSP references are ingested.
        fs::write(
            temp_dir.path().join("src/caller.rs"),
            "pub fn indirect_dispatch() -> fn(&str) -> usize {\n    compute_token\n}\n",
        )
        .expect("write src/caller.rs");

        let graph = CodeGraph::open_in_memory().expect("open graph");
        graph.index_directory(temp_dir.path()).expect("index");
        assert!(
            graph
                .find_callers("compute_token")
                .expect("find_callers before lsp")
                .is_empty()
        );

        let caller_abs = temp_dir
            .path()
            .join("src")
            .join("caller.rs")
            .to_string_lossy()
            .replace('\\', "/");
        let caller_uri = if caller_abs.starts_with('/') {
            format!("file://{caller_abs}")
        } else {
            format!("file:///{caller_abs}")
        };

        let locations = vec![
            // Declaration inside src/target.rs should not create a self-edge.
            LspLocation {
                uri: "file:///workspace/src/target.rs".to_string(),
                range: LspRange {
                    start: LspPosition {
                        line: 0,
                        character: 7,
                    },
                    end: LspPosition {
                        line: 0,
                        character: 20,
                    },
                },
            },
            // Line 1 (0-based) => 1-based line 2 inside indirect_dispatch.
            LspLocation {
                uri: caller_uri,
                range: LspRange {
                    start: LspPosition {
                        line: 1,
                        character: 4,
                    },
                    end: LspPosition {
                        line: 1,
                        character: 17,
                    },
                },
            },
        ];

        let inserted = graph
            .ingest_lsp_references("compute_token", &locations)
            .expect("ingest lsp references");
        assert_eq!(inserted, 1);

        // Idempotent on re-ingestion.
        let inserted_again = graph
            .ingest_lsp_references("compute_token", &locations)
            .expect("re-ingest lsp references");
        assert_eq!(inserted_again, 0);

        let callers = graph.find_callers("compute_token").expect("find_callers");
        assert_eq!(callers.len(), 1);
        assert_eq!(callers[0].name, "indirect_dispatch");

        let impact = graph
            .get_change_impact("compute_token", 4)
            .expect("get_change_impact");
        assert!(
            impact
                .affected_symbols
                .contains(&"indirect_dispatch".to_string())
        );
        assert!(impact.affected_files.contains(&"src/caller.rs".to_string()));
    }
}
