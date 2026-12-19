> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Barq

Barq is a Rust + GPUI agentic coding IDE built on [Zed](https://github.com/zed-industries/zed), unifying the `CodeWithJuber` verification and memory stack in isolated `crates/barq_*` workspace crates:

- **`barq_bridge` (`barq-daemon`):** JSON-RPC 2.0 ACP v1.0 host and MCP stdio hub supervising Mizan (server-mode SSE chat streaming, Tadbir permission holds, `auto`/`auto_edits`/`ask`/`plan` modes, Sakk receipts, Isnad grades) and `forge-cortex` with SHA-256 tool-list digest pinning.
- **`barq_forge`:** Automatic ForgeKit v2.7.0 integration bundling unmodified ForgeKit resources with consent-gated `.forge/` onboarding, read-only `AGENTS.md`/`CLAUDE.md` precedence shadow detection, and `forge-cortex` registration.
- **`barq_memory`:** Embedded `hikmah-stack` v3.1.0 provenance memory, hash-chained JSONL ledger verification, and `.forge/state.md` session handoff.
- **`barq_router`:** TLS-enabled Anthropic/OpenAI/local model router, OS keychain & encrypted vault credential lookup, cache-first 4-zone prompt engine, hard budget breaker, and eval calibration.
- **`barq_codegraph` & `barq_harness`:** Tree-sitter Merkle watcher, LSP call/impact graph, hybrid FTS5 + dense vector search, Adaptive Edit Router, and 3-strike doom-loop breaker.
- **`barq_sandbox` & `barq_worktree`:** Fail-closed OS sandboxing, host egress proxy, parallel CoW Git worktrees, and SHA-256 branching checkpoints.
- **`barq_ui`:** Native GPUI Barq Cockpit (`forge dash` metrics, worktree merge/discard, Sakk/Isnad badges, ForgeKit onboarding card), Spec-Driven Development (SDD) pane, and MultiBuffer governance badges.

## Current Status (Local Development Branch `barq-main`)

This branch is under active pre-release development:

- Barq runs `Mizan` (`barq-daemon`) as the default agent with Zed cloud AI, Copilot auto-init, Zeta cloud edit predictions, telemetry, and `zed.dev` auto-updates disabled by default.
- Mizan server-mode ACP routing (`https://mizan.jubershaikh.com`, v3.3.0, Keychain `barq`/`mizan_api_key`) is live-verified for `GET /api/health`, `GET /api/auth/me`, `GET /api/chat/approvals`, and `POST /api/chat/stream` (`plan` mode SSE); interactive tool-approval/stop/Sakk live turns and out-of-process sidecar supervision remain pending.
- Bundle IDs (`dev.zed.Zed*`), `zed://` URL scheme migration, and Keychain/config migration from legacy Zed directories remain intentionally untouched pending dedicated security review.

## Building and Testing Locally

Run scoped checks on the Barq crates or check the `barq` desktop binary:

```sh
cargo test -p barq_bridge -p barq_ui -p barq_forge -p barq_router -p barq_memory -p barq_worktree -p barq_harness -p barq_codegraph -p barq_sandbox
cargo check -p zed --bin barq
./script/check-licenses
```

On macOS, `script/build-barq-mac` packages `target/barq/Barq.app` along with bundled ForgeKit resources.

## Lineage and Licensing

Barq is built on **Zed** by **Zed Industries, Inc.** Upstream copyright notices, third-party attributions, and dual/mixed license terms are preserved in [LICENSE-GPL](./LICENSE-GPL) and [LICENSE-APACHE](./LICENSE-APACHE). Original `crates/barq_*` crates and bundled `@codewithjuber/forgekit` are MIT/Apache-2.0 licensed as declared in their respective `Cargo.toml` and `LICENSE` files.
