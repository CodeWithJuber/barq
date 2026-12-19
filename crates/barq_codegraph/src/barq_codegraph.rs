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

    #[test]
    fn go_to_implementation_resolves_rust_typescript_and_python_implementations() {
        let temp_dir = TempDir::new().expect("temp dir");
        fs::create_dir_all(temp_dir.path().join("src")).expect("mkdir src");

        fs::write(
            temp_dir.path().join("src/repo.rs"),
            "pub trait Repository {\n    fn save(&self, item: &str);\n}\n\
             pub struct PostgresRepository;\n\
             impl Repository for PostgresRepository {\n    fn save(&self, _item: &str) {}\n}\n\
             pub trait Cache<T> {\n    fn load(&self) -> Option<T>;\n}\n\
             pub struct MemoryCache<T>(std::marker::PhantomData<T>);\n\
             impl<T> crate::Cache<T> for MemoryCache<T> {\n    fn load(&self) -> Option<T> { None }\n}\n",
        )
        .expect("write src/repo.rs");

        fs::write(
            temp_dir.path().join("src/repo.ts"),
            "export interface Repository {\n    save(item: string): void;\n}\n\
             export class BaseStore {}\n\
             export class RedisRepository extends BaseStore implements Repository {\n    save(item: string): void {}\n}\n",
        )
        .expect("write src/repo.ts");

        fs::write(
            temp_dir.path().join("src/widget.tsx"),
            "export class ComponentWidget implements Repository {\n    save(item: string): void {}\n}\n",
        )
        .expect("write src/widget.tsx");

        fs::write(
            temp_dir.path().join("src/repo.py"),
            "class Repository:\n    pass\n\n\
             class SqliteRepository(Repository):\n    def save(self, item):\n        return item\n",
        )
        .expect("write src/repo.py");

        let graph = CodeGraph::open_in_memory().expect("open graph");
        graph.index_directory(temp_dir.path()).expect("index");

        let repo_impls = graph
            .go_to_implementation("Repository")
            .expect("go_to_implementation Repository");
        let names: Vec<&str> = repo_impls
            .iter()
            .map(|record| record.name.as_str())
            .collect();
        assert!(
            names.contains(&"impl Repository for PostgresRepository"),
            "missing Rust impl in {names:?}"
        );
        assert!(
            names.contains(&"RedisRepository"),
            "missing TS impl in {names:?}"
        );
        assert!(
            names.contains(&"ComponentWidget"),
            "missing TSX impl in {names:?}"
        );
        assert!(
            names.contains(&"SqliteRepository"),
            "missing Python impl in {names:?}"
        );

        let base_impls = graph
            .go_to_implementation("BaseStore")
            .expect("go_to_implementation BaseStore");
        assert_eq!(base_impls.len(), 1);
        assert_eq!(base_impls[0].name, "RedisRepository");

        let cache_impls = graph
            .go_to_implementation("Cache")
            .expect("go_to_implementation Cache");
        assert_eq!(cache_impls.len(), 1);
        assert_eq!(cache_impls[0].name, "impl Cache for MemoryCache");
        assert_eq!(cache_impls[0].kind, "impl");

        assert!(
            graph
                .find_callers("Repository")
                .expect("find_callers Repository")
                .is_empty()
        );
    }

    #[test]
    fn find_http_routes_extracts_rust_python_typescript_and_go_handlers() {
        let temp_dir = TempDir::new().expect("temp dir");
        fs::create_dir_all(temp_dir.path().join("src")).expect("mkdir src");

        fs::write(
            temp_dir.path().join("src/routes.rs"),
            "#[get(\"/api/health\")]\n\
             pub fn health_check() -> &'static str { \"ok\" }\n\
             #[post(\"/api/users\")]\n\
             pub fn create_user() {}\n\
             #[put(\"/api/users/{id}\")]\n\
             pub fn update_user() {}\n\
             #[delete(\"/api/users/{id}\")]\n\
             pub fn delete_user() {}\n\
             #[patch(\"/api/users/{id}\")]\n\
             pub fn patch_user() {}\n\
             pub fn build_router(router: Router) -> Router {\n\
                 router.route(\"/api/orders\", list_orders)\n\
             }\n\
             pub fn non_route_lookup(map: &Map) {\n\
                 let _value = map.get(\"session_id\");\n\
             }\n",
        )
        .expect("write src/routes.rs");

        fs::write(
            temp_dir.path().join("src/routes.py"),
            "@app.get(\"/py/items\")\n\
             def list_items():\n    return []\n\n\
             @router.post(\"/py/orders\")\n\
             def create_order():\n    return {}\n\n\
             @bp.route(\"/py/legacy\")\n\
             def legacy_handler():\n    return \"ok\"\n",
        )
        .expect("write src/routes.py");

        fs::write(
            temp_dir.path().join("src/routes.ts"),
            "export function registerRoutes(app: any, router: any) {\n\
                 app.get(\"/ts/users\", listUsers);\n\
                 router.post(\"/ts/sessions\", createSession);\n\
             }\n\
             export class OrdersController {\n\
                 @Get(\"/ts/orders\")\n\
                 listOrders() { return []; }\n\
             }\n\
             app.get(\"/ts/top\", topHandler);\n",
        )
        .expect("write src/routes.ts");

        fs::write(
            temp_dir.path().join("src/routes.go"),
            "package main\n\
             func registerGoRoutes(mux *http.ServeMux, r *gin.Engine) {\n\
                 mux.HandleFunc(\"/go/health\", healthHandler)\n\
                 r.GET(\"/go/metrics\", metricsHandler)\n\
                 r.POST(\"/go/webhooks\", webhookHandler)\n\
             }\n",
        )
        .expect("write src/routes.go");

        let graph = CodeGraph::open_in_memory().expect("open graph");
        graph.index_directory(temp_dir.path()).expect("index");

        let routes = graph.find_http_routes().expect("find_http_routes");
        let pairs: Vec<(&str, &str)> = routes
            .iter()
            .map(|(route, record)| (route.as_str(), record.name.as_str()))
            .collect();

        for expected in [
            ("/api/health", "health_check"),
            ("/api/orders", "build_router"),
            ("/api/users", "create_user"),
            ("/api/users/{id}", "update_user"),
            ("/api/users/{id}", "delete_user"),
            ("/api/users/{id}", "patch_user"),
            ("/py/items", "list_items"),
            ("/py/orders", "create_order"),
            ("/py/legacy", "legacy_handler"),
            ("/ts/users", "registerRoutes"),
            ("/ts/sessions", "registerRoutes"),
            ("/ts/orders", "listOrders"),
            ("/ts/top", "route:/ts/top"),
            ("/go/health", "registerGoRoutes"),
            ("/go/metrics", "registerGoRoutes"),
            ("/go/webhooks", "registerGoRoutes"),
        ] {
            assert!(
                pairs.contains(&expected),
                "missing expected route {expected:?} in {pairs:?}"
            );
        }
        assert!(
            !pairs.iter().any(|(route, _)| *route == "session_id"),
            "non-route map.get call leaked into routes: {pairs:?}"
        );

        // Removing a file removes its routes on incremental re-index.
        fs::remove_file(temp_dir.path().join("src/routes.go")).expect("remove routes.go");
        graph.index_directory(temp_dir.path()).expect("reindex");
        let after_delete = graph
            .find_http_routes()
            .expect("find_http_routes after delete");
        assert!(
            !after_delete
                .iter()
                .any(|(route, _)| route.starts_with("/go/"))
        );
    }

    #[test]
    fn hybrid_rrf_search_beats_bm25_and_vector_only_on_mixed_query() {
        let temp_dir = TempDir::new().expect("temp dir");

        // Exact-keyword heavy decoy: high BM25 term frequency for `verify_hmac_signature`,
        // diluted with unrelated terms and zero conceptual overlap.
        fs::write(
            temp_dir.path().join("bm25_decoy.rs"),
            "pub fn legacy_helper() {\n\
                 // verify_hmac_signature verify_hmac_signature verify_hmac_signature verify_hmac_signature\n\
                 // database_pool socket_buffer render_triangle audio_mixer filesystem_cache\n\
                 // network_packet shader_pipeline keyboard_layout window_compositor printer_spool\n\
                 let value = \"verify_hmac_signature verify_hmac_signature\";\n\
                 let _unused = value;\n\
             }\n",
        )
        .expect("write bm25_decoy.rs");

        // Conceptual-embedding decoy: strong semantic match on cryptographic token authentication,
        // without the exact target symbol name.
        fs::write(
            temp_dir.path().join("vector_decoy.rs"),
            "pub fn cryptographic_token_authentication_guide() -> &'static str {\n\
                 \"cryptographic token authentication cryptographic token authentication\"\n\
             }\n",
        )
        .expect("write vector_decoy.rs");

        // Additional conceptual fillers so the decoys fall further behind in their weak modality.
        fs::write(
            temp_dir.path().join("filler_a.rs"),
            "pub fn cryptographic_token_notes() { let notes = \"cryptographic token authentication\"; let _unused = notes; }\n",
        )
        .expect("write filler_a.rs");
        fs::write(
            temp_dir.path().join("filler_b.rs"),
            "pub fn token_authentication_audit() { let audit = \"cryptographic token authentication\"; let _unused = audit; }\n",
        )
        .expect("write filler_b.rs");
        fs::write(
            temp_dir.path().join("filler_c.rs"),
            "pub fn cryptographic_authentication_policy() { let policy = \"cryptographic token authentication\"; let _unused = policy; }\n",
        )
        .expect("write filler_c.rs");

        // Target symbol: combines exact symbol identifier + conceptual domain terms.
        fs::write(
            temp_dir.path().join("target.rs"),
            "pub fn verify_hmac_signature(token: &str) -> bool {\n\
                 // Performs cryptographic token authentication.\n\
                 !token.is_empty()\n\
             }\n",
        )
        .expect("write target.rs");

        let graph = CodeGraph::open_in_memory().expect("open graph");
        graph.index_directory(temp_dir.path()).expect("index");

        // BM25-dominant exact symbol query ranks the keyword-stuffed decoy first.
        let exact_only = graph
            .hybrid_search(
                "verify_hmac_signature",
                5,
                800,
                CompressionLevel::L0FullBody,
            )
            .expect("exact search");
        assert!(!exact_only.is_empty());
        assert_eq!(exact_only[0].name, "legacy_helper");

        // Conceptual-only query ranks the conceptual decoy first.
        let conceptual_only = graph
            .hybrid_search(
                "cryptographic token authentication",
                5,
                800,
                CompressionLevel::L0FullBody,
            )
            .expect("conceptual search");
        assert!(!conceptual_only.is_empty());
        assert_eq!(
            conceptual_only[0].name,
            "cryptographic_token_authentication_guide"
        );

        // Mixed exact-symbol + conceptual query: RRF (k = 60) ranks `verify_hmac_signature` #1,
        // beating both the BM25-only winner and the vector-only winner.
        let hybrid_hits = graph
            .hybrid_search(
                "verify_hmac_signature cryptographic token authentication",
                5,
                800,
                CompressionLevel::L0FullBody,
            )
            .expect("hybrid search");
        assert!(!hybrid_hits.is_empty());
        assert_eq!(hybrid_hits[0].name, "verify_hmac_signature");
    }

    #[test]
    fn open_file_migrates_legacy_edges_primary_key_idempotently() {
        let temp_dir = TempDir::new().expect("temp dir");
        let db_path = temp_dir.path().join("legacy.sqlite");
        {
            let conn = sqlez::connection::Connection::open_file(&db_path.to_string_lossy());
            conn.exec(
                "CREATE TABLE edges (
                    caller_id TEXT NOT NULL,
                    caller_name TEXT NOT NULL,
                    callee_name TEXT NOT NULL,
                    PRIMARY KEY (caller_id, callee_name)
                );",
            )
            .expect("prepare legacy edges")()
            .expect("create legacy edges");
            conn.exec(
                "INSERT INTO edges (caller_id, caller_name, callee_name)
                 VALUES ('a.rs:caller:1', 'caller', 'callee')",
            )
            .expect("prepare insert")()
            .expect("insert legacy edge");
        }

        let graph = CodeGraph::open_file(&db_path).expect("open and migrate");
        drop(graph);
        // Re-opening is idempotent.
        let reopened = CodeGraph::open_file(&db_path).expect("reopen migrated");
        assert_eq!(reopened.symbol_count().expect("symbol count"), 0);
    }
}
