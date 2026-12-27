# Barq Architecture & Reference

Barq is a deterministic, kernel-sandboxed, native Rust agentic AI coding IDE built on top of Zed/GPUI.

## Crate Architecture

| Crate | Path | Responsibility |
| --- | --- | --- |
| `barq_memory` | `crates/barq_memory` | Hikmah hash-chained JSONL ledger (`.hikmah/memory.jsonl`), `.forge/state.md` bounded handoff store, secret rejection, memory kill-switch (`.barq/memory-config.json` / `BARQ_MEMORY`), and claim-conflict resolution. |
| `barq_worktree` | `crates/barq_worktree` | Isolated checkpoint store using temporary Git indexes (`CheckpointStore`, `RewindMode`) and parallel agent worktrees under `.barq/worktrees/` (`ParallelWorktreeManager`, `PortAllocator`). |
| `barq_codegraph` | `crates/barq_codegraph` | Incremental Merkle-diff tree-sitter code graph (`.barq/codegraph.sqlite`), `atlas_has` symbol checks, recursive impact queries, hybrid BM25/vector RRF search, `preview_edit`, and `LspStdioClient`. |
| `barq_sandbox` | `crates/barq_sandbox` | Fail-closed OS kernel sandboxing (macOS Seatbelt, Linux bubblewrap, Windows AppContainer plan), `HostFilesystemLocation` canonical symlink/protected-path guards, secret-env filtering, and egress proxy/broker. |
| `barq_router` | `crates/barq_router` | Four-zone prompt caching assembler (`PromptAssembler`, `CacheAuditor`), `HardBudgetBreaker`, `AsyncOsKeychain` + local vault fallback, Anthropic/OpenAI-compatible HTTP clients, local inference scheduling, and `evaluate_suite` / `score_calibration` evals. |
| `barq_harness` | `crates/barq_harness` | Adaptive edit strategy router (`select_edit_route`: `LspRename`, `Hashline`, `StructureAwareDiff`, `FastApply`), atomic hashline and LSP edit application, doom-loop breaker, and 6-phase edit state machine. |
| `barq_bridge` | `crates/barq_bridge` | Headless `barq-daemon` binary implementing ACP v1.0 JSON-RPC 2.0 over stdio, subprocess supervision, MCP tool-list SHA-256 pinning (`.barq/mcp-pins.json`), and CLI subcommands. |
| `barq_ui` | `crates/barq_ui` | Native GPUI Cockpit (`BarqCockpitView`), Spec-Driven Development pane (`SddSpecPaneView`), MultiBuffer `GovernanceBadgeView`, and live `BarqDaemonClient`. |

## Local macOS Build

Build the native `Barq.app` bundle (containing `barq`, `barq-cli`, and `barq-daemon` inside `Barq.app/Contents/MacOS/`) with:

```bash
./script/build-barq-mac            # debug build (default)
./script/build-barq-mac --release  # release build
```

Prerequisites:
- Full Xcode installed and selected (`sudo xcode-select -s /Applications/Xcode.app/Contents/Developer`)
- Apple Metal Toolchain (`xcodebuild -downloadComponent MetalToolchain`, verified via `xcrun --find metal`)

Launch the resulting bundle:

```bash
open target/barq/Barq.app
```

## `barq-daemon` CLI Reference

Global options:
- `--repo <PATH>`: Repository root directory (defaults to current working directory).
- `--pin-file <PATH>`: Path to MCP SHA-256 pin store (defaults to `<repo>/.barq/mcp-pins.json`).

Subcommands (default when omitted: `serve`):

| Subcommand | Description |
| --- | --- |
| `serve` | Run the ACP v1.0 JSON-RPC 2.0 server over stdin/stdout. |
| `verify-ledger [--expect-head <HASH>] [--json]` | Verify the Hikmah hash-chained ledger. |
| `forge-verify [--json]` | Run `forge verify` and return the 4-state verdict. |
| `probe-mcp [--json]` | Probe configured MCP servers and pin/verify their tool-list SHA-256 digests. |
| `status [--json]` | Print Barq memory, handoff, and managed MCP server status. |
| `session-start [--query <QUERY>] [--json]` | Emit bounded SessionStart memory & handoff context. |
| `memory-control <on\|off>` | Toggle persistent memory on or off. |
| `doctor [--json]` | Run unified diagnostics across sandbox, ledger, handoff, and codegraph. |
| `codegraph-index [--json]` | Incrementally index repository code into `.barq/codegraph.sqlite`. |
| `atlas-has <SYMBOL> [--json]` | Anti-hallucination symbol existence check. |
| `impact <SYMBOL> [--depth <N>] [--json]` | Transitive recursive CTE blast-radius impact query for a symbol (default depth `6`). |
| `code-search <QUERY> [--limit <N>] [--budget <N>] [--json]` | Hybrid BM25 + dense vector + RRF code search within a token budget. |
| `sandbox-run <COMMAND...>` | Execute a command inside the fail-closed OS kernel sandbox. |
| `contract check\|status\|bundle [--base <REV>]\|run [--gate <ID>]\|sign --gate <ID> --by <NAME> [--note <TEXT>] [--json]` | Requirement contract (`.barq/contract.yaml`): `check` validates it, `run` executes its machine gates and stores evidence, `status` shows what the stored evidence and sign-offs say (runs nothing), `sign` records a person's decision on a human gate (interactive terminal only). `run` exits non-zero if any gate that ran did not pass. |
| `review [--base <REV>] [--json]` | Ranks what changed in the working tree against a revision (default `HEAD`), riskiest first, including untracked files. Information only: it never fails a check, and it reads git, not the contract. |
| `cockpit-status [--json]` | Emit a `CockpitStatusSnapshot` JSON or status summary. |
| `budget-status [--json]` | Emit only the spend caps and today's spend (reads `BARQ_BUDGET_*` and the ledger, touches nothing in the repo). The welcome page and Mizan panel "Budget cap" cards run it. |
| `eval --suite <PATH> [--k <N>] [--json]` | Evaluate a benchmark suite JSON file (`pass@k`, `pass^k`, and calibration scorecard). |
| `worktree-create <TASK_ID> [--json]` | Provision an isolated parallel agent git worktree for a task. |
| `worktree-list [--json]` | List provisioned parallel agent worktrees for the repository. |
| `worktree-merge <TASK_ID> [--json]` | Merge `agent/<task_id>` (`--no-ff`) into `HEAD`, remove the worktree, and delete the branch. |
| `worktree-discard <TASK_ID> [--json]` | Force-remove the worktree and delete `agent/<task_id>` if present. |
| `conflict-resolve <CLAIM_KEY> <approve\|supersede\|purge> [--value <VALUE>] [--json]` | Resolve active Hikmah claim conflicts for `claim_key`. |
| `keychain-check [--json]` | Perform a read-only probe of OS keychain backend availability. |
| `preview-edit <FILE> --content-file <PATH> [--json]` | Preview syntax validity and symbol additions/removals using CodeGraph. |

## ACP `session/prompt` Command Reference

When running `barq-daemon serve`, `session/prompt` dispatches the following slash commands (also listed by `/status`):

- **Session & Memory:** `/session-start`, `/memory-inspect`, `/memory-forget <trace_id> [reason]`, `/memory-off`, `/memory-on`, `/conflict-resolve <claim_key> <approve|supersede|purge> [value]`, `/verify-ledger`, `/handoff`, `/recall <query>`
- **Checkpoints & Worktrees:** `/checkpoint [label]`, `/rewind-preview <checkpoint_id>`, `/rewind <checkpoint_id> [files|thread]`, `/worktree-provision <task_id> <slug>`, `/worktree-merge <task_id>`, `/worktree-discard <task_id>`
- **CodeGraph & Edits:** `/codegraph-index`, `/atlas-has <symbol>`, `/impact <symbol>`, `/code-search <query>`, `/hashline-render <relative_path>`, `/edit-route <rename|patch|refactor> <tokens> <lines>`, `/lsp-apply-edits <json>`, `/lsp-rename-preview <json>`, `/preview-edit <json>`
- **Sandbox, Verification & Cockpit:** `/sandbox-doctor`, `/sandbox-run <program> [args...]`, `/forge-verify`, `/probe-mcp`, `/budget-status`, `/cockpit-status`, `/steer <instruction>`, `/eval-scorecard <json>`, `/status`

## Kernel Sandbox & MCP Pinning Model

### Kernel Sandbox (`barq_sandbox`)
- **Workspace & Protected Path Guard:** `HostFilesystemLocation::capture` and `capture_write` canonicalize target paths and reject symlink escapes outside the workspace (`PathEscape`) as well as writes into protected control paths such as `.git/hooks` and `.barq/` (`ReadOnlyProtectedPath`).
- **OS Enforcement:** `SandboxPolicy::for_workspace` strips secret-like environment variables (`is_secret_env_name`), denies outbound network access by default (`NetworkDenied`), and executes commands under macOS Seatbelt profiles (`build_macos_seatbelt_profile`), Linux bubblewrap (`build_linux_bwrap_args`), or Windows AppContainer plans (`build_windows_appcontainer_plan`), with optional egress proxy mediation (`run_sandboxed_with_egress_proxy`).

### ForgeKit version display
- The ForgeKit version shown is the doctor report's when it has run, otherwise the bundle's own `VERSION` file (`barq_forge::bundled_forgekit_version`: a file read, no Node, no consent, resolved once). Cockpit shows `ForgeKit v<version>` or `ForgeKit (version unknown)` when neither is available, and the Home row puts `v<version>` in its detail line. Onboarding, Welcome and Settings text names no version, so a ForgeKit bump needs no copy edit. Not built: an update channel or `forgekit_update_check`; there is no release feed to check yet (see PROGRESS P2-4).

### Requirement contract (`barq_harness::contract`)
- **What it is:** `.barq/contract.yaml` in the workspace states what was asked (`requirement`, `title`), what is out of scope (`scope.in` / `scope.out`), the `assumptions`, and the `acceptance_gates`: `machine` gates (a `check` command, optional `establishes` and `timeout_secs`) and `human` gates (an `owner` and the `question` they judge). Unknown fields are rejected, so a policy the harness does not enforce (for example `completion:`) fails loudly instead of looking enforced. The file must be a regular file of at most 64 KiB; symlinks are not followed.
- **What Barq does with it today:** with `barq.harness_auto_inject` on, the bridge puts the contract (gates first, every value flattened to one bounded line; so are the error notes for an unusable file, which quote values from it) in the harness block on the first turn, again when its meaning changes (`Contract::hash` ignores comments and formatting but not a gate's command), and says once if the file becomes unusable or is removed. The timeline shows it as `requirement contract (N gates)`. With it goes the gate status, so the agent sees what "done" still lacks: which machine gates passed, failed or have not run, which human gates wait for a person, and which are signed. It is a record of earlier `contract run`s and sign-offs (the evidence file lives in the repo and is not re-run), and a turn speaks again, as `gate status updated`, only when that state moves. A record that cannot be read is reported as unreadable, never as "nothing has run".
- **Running gates (`barq-daemon contract run`):** each machine gate's `check` is a shell command from the contract file, run one after another in the repo root with your own permissions, as if you had typed it. It is not sandboxed (real checks need the real toolchain); wrap a check in `barq-daemon sandbox-run ...` to isolate it. Variables whose names look secret (`*_TOKEN`, `*_KEY`, ...) are removed from a gate's environment. `timeout_secs` defaults to 300 s and is capped at 3600 s; on timeout only the shell is killed, not processes it started. Review the contract like code before running it: it is a list of commands.
- **Evidence:** `.barq/evidence/contract-gates.json` records, per gate, the outcome, exit code and duration, plus the hash of the contract it was made against. Output is shown on the terminal but never stored. Evidence made against an edited contract is ignored (`stale_evidence`), so a changed gate cannot inherit an old pass. Saving never follows a link: `.barq` and `.barq/evidence` must be real directories and the temp file is created exclusively, so a repo cannot point the write at another file. The file is a plain local record, not signed or tamper-evident: anything that can write the repo can forge it, so treat it as a convenience and rerun in CI for trust.
- **Verdict:** `complete` needs every machine gate passed *and* every human gate signed for this exact contract.
- **Sign-off (`barq-daemon contract sign --gate <ID> --by <NAME>`):** shows the contract title, hash, the gate's owner and question, and records the decision only after you type `yes`. It refuses without an interactive terminal, so an agent's shell cannot sign through the normal command. **Sign-offs are stored outside the repo**, in your per-user data directory (`<data dir>/Barq/contract-signoffs/<key>.json`, key = hash of the repo's real path; `BARQ_DATA_DIR` overrides the directory), so a cloned repo cannot arrive pre-signed: a `.barq/evidence/signoffs.json` inside a repo is never read, and `contract status` says it ignored one. Each signature is tied to the contract hash: **any edit to the contract voids every signature** (`stale_signoffs`), and the same contract in another checkout is unsigned (the key is the repo path, so deleting a repo and re-cloning it at the same path with an identical contract counts as signed again). The signer is the name you typed, not an authenticated identity. **This is not a security boundary:** anything running as you can allocate a terminal or write that file. Contract text shown in the prompt is stripped of control characters so a hostile contract cannot repaint the screen. Gate *evidence* (`contract-gates.json`) still lives in the repo and can be shipped by a repo; treat a `passed` you did not run yourself accordingly.
- **Risk-ranked review (`barq-daemon review`):** orders the changed files by where a person should look first. High: paths with a whole word like `auth`, `secret`, `token`, `permission`, `sandbox`, `crypto`, `migration`; build and lock files (`Cargo.toml`, `Cargo.lock`, `package.json`, lockfiles, `Dockerfile`, `build.rs`); `.github/workflows/`; a deleted test file; 500+ changed lines. Medium: 150+ changed lines, or a source file changed when **no** test file was added or modified anywhere in the diff (a deleted test does not count). These are heuristics on the path, the size and the file set (fixed lists of sensitive words, build manifests and source extensions; a name outside them rates Low). Tests written inside the same source file (for example a Rust `#[cfg(test)]` module) are invisible to it, so on such code the "no test file changed" flag appears even when tests were added. It does not know which test covers which file, does not read the code, and a Low rating is not a finding that the change is safe. The contract's `scope` is free text, so it is not used here. Untracked files are counted by their newlines (first 1 MiB); `--base` may not start with `-`.
- **Review bundle (`barq-daemon contract bundle [--base <REV>]`):** prints one markdown page for a reviewer: the contract hash, the verdict, every gate with its result (machine gates show the command and the exit code and time of the stored run; human gates show who signed and when, or who still has to), the assumptions and scope, and the changed files ranked by risk against a revision. It runs nothing and writes nothing (redirect it yourself). Evidence or sign-offs from an earlier version of the contract are called out and not shown as results. Contract text, sign-off names and file names are untrusted, so each is printed only inside a markdown code span (control characters become spaces, backticks become quotes, backslashes and table pipes are escaped): nothing in it can become a link, an image, HTML or fake emphasis, or break a table row. It needs a git repo and fails, printing nothing, when git does. It repeats the limits above (evidence is repo-resident and not tamper-evident; a sign-off is a typed name; low risk is not a safety claim).
- **Not built yet:** an override record (a person accepting a failed machine gate), authenticated or signed identities (would need a key in the Keychain), a contract diff, an approver, running gates from inside the editor, and any check that stops an agent from editing `.barq/contract.yaml` to weaken its own gates. The injected contract is reference data for the agent; only `contract run` and `contract sign` record anything.

### ForgeKit Guard Modes & Harness Context (`barq_forge`, `barq_bridge`)
- **Per-guard modes:** `barq.forgekit_guards` maps a bundled ForgeKit guard id (from `hooks/hooks.json`) to `warn` or `off`; the default is `block`. `GuardPolicy::resolve` reads it over the bundled registry, and the local guard sweep and the cockpit honour it (`off` is skipped and reported as `Disabled`, `warn` reports without blocking). The hard guards (`protect-paths`, `dep-gate`, `completion-gate`, `cortex:plan-gate`) can be turned down only by the user, and doing so is shown on the Home guard row. A project layer may only tighten a mode; a looser project value is rejected into `GuardPolicy::rejected()`. Edit modes in Settings -> ForgeKit -> Guards.
- **Automatic harness context:** with `barq.harness_auto_inject` (default on; `barq.forgekit_inject_token_cap`, default 2048 estimated tokens, 256-16384, sets how large the first-turn block may be, later turns get 3/8; the timeline step shows bytes, ~tokens and the cap) the bridge puts a `<barq-harness-context>` block in front of each Mizan turn: the first turn carries the ForgeKit handoff (`.forge/state.md`), Hikmah recall and any changed guard modes, later turns add only new per-prompt recall. It is capped at 8 KB on the first turn and 3 KB after by default (the cap above), is labelled reference data, neutralises planted copies of its own tag, runs no subprocess, writes nothing to the workspace, and is counted by the budget estimate. The turn timeline shows a "Harness context added" step. `forge preflight` is not part of it yet.
- **Approvals:** a call Mizan holds is shown as a card with its real title and input. The card waits as long as Mizan does (`expires_in`, 10 minutes by default). If no one answers, or Barq closes, Barq gives the approval up (`DELETE /api/chat/approvals/{id}`) so nothing stays pending on the server, and the turn goes on. "Always allow" is not offered for a call Mizan asks about every time. The answer is only ever sent to the configured server. An error from Mizan is shown as its message, without the JSON.
- **File tools for Mizan:** with a project open, each message offers Mizan's model four tools that Barq runs itself: `list_files`, `read_file`, `write_file` and `edit_file`, with the project folder's name (never its path). Mizan then keeps its own server-side file tools out of that message, so "create a file" makes it in the IDE. Files are read and saved by the app, so open editors and the review of agent edits see them. **What the model reads goes to the Mizan server**, and reading and listing never ask first; whether a change asks is the chat's mode (`auto` and `auto_edits` do not ask in Barq). In `ask` mode Barq keeps to it by itself: a change that matches no answer given in Barq is asked about in Barq before anything is saved. The server may tighten the mode, never loosen it. Every call is checked on this machine, whatever the mode or the guard setting: nothing outside the project or through a link that leads out; nothing under a name that starts with a dot, apart from a short list of ordinary ones such as `.gitignore` and `.github` (`OPEN_DOT_NAMES` in `client_tools.rs`), because the others hold keys or make git, an editor or an agent start programs; no key or credential files; nothing the `private_files` or `file_scan_exclusions` setting covers; no saving over changes the person has not saved; no change in plan mode; and no text that Mizan shortened or covered on the way, because saving it would damage the file. The server gets a plain refusal, never this computer's paths. Without an open folder (a single file does not count) nothing is offered. There is no tool to run commands yet. Only the first folder of a multi-folder project is covered.
- **Enforcement on held Mizan calls:** apart from its own file tools, the bridge only sees tool calls Mizan holds for approval, so `protect-paths` is enforced there and nowhere else. A held write whose target hits a protected segment (`.git/hooks`, `.git/config`, `.git/HEAD`, `/.ssh/`, `/.aws/`, `/etc/`, one list in `barq_sandbox::PROTECTED_WRITE_SEGMENTS` shared with `barq_forge`) or resolves outside the workspace or into `.git` (symlinks and `..` are resolved; the target is also compared with `.`/`..`, repeated slashes and case normalised; a target that cannot be resolved at all counts as outside) is refused without a prompt in `block` mode (the default; an unrecognised mode also blocks), asks with a `[GUARD WARNING: protect-paths]` title in `warn` mode, and is ungated in `off` mode. Calls Mizan runs without holding them (`auto` mode) are not gated, and shell commands are not parsed for write targets (as in ForgeKit's own hook, which reads `file_path`/`path`); only input keys such as `path`, `file_path`, `filename`, `new_path` are judged. Workspace escapes used to be escalated to the developer; they are now refused unless `protect-paths` is set to `warn`.
- **Model picker:** when a Mizan session opens, the daemon asks the server for the models this person may pick (`GET /api/models`, one page of up to 200, fetched once per daemon) and offers them as a `model` config option, which the panel draws as its Model selector; the server's own default is selected until something else is picked. A pick is sent as `model_override` on that session's next chat requests; picking the default again clears it. Prices in the list come from the server and are left out when it gives none. If the list cannot be fetched (no key, server down, timeout), the picker is simply not offered and the session still opens. A pick lasts for the session; to start every new Barq thread on a model, set `agent_servers.barq-daemon.default_config_options.model` (Zed's existing default-option mechanism). The list is fetched when a session opens, so the Keychain is read then rather than at the first message.
- **Mizan spend:** a Mizan turn that ran to its end (a `done` frame, or the stream closing) is charged the `cost_usd` the `done` frame reports (top level or under `usage`; a negative or non-numeric figure is ignored). A figure Mizan marks `cost_estimated` can raise the charge but never lower it below Barq's own estimate. Without one it is charged its pre-send upper bound, priced from the picked model's own prices in the models list when the server gave both, else from a built-in stand-in table (an estimate, not a bill). An errored stream, a cancel at a permission prompt and a turn the cap refused are not charged. Each charge is appended to `spend-ledger.jsonl` in Barq's per-user data directory (`BARQ_DATA_DIR` overrides it), one line per turn. Every daemon re-reads today's total (machine-local date) before it prices a turn, so the daily cap holds across restarts and across open windows, and `barq-daemon cockpit-status`, which the Cockpit runs as a separate process, shows the same figure. Task spend is kept per daemon in memory, so a separate-process view shows it as 0. The "Budget cap" cards on the welcome page and in the Mizan panel read the configured caps and today's total through `barq-daemon budget-status` at startup, when a budget setting changes and when a turn stops, so their task line stays at $0.00 and only the daily line moves.
- **Per-turn cost:** after each charged turn the daemon sends an ACP `usage_update`: its cost is the session total in USD and its `_meta` carries `turn_usd`, `turn_estimated` and `estimated` (the total holds an estimate). The panel's usage label reads `<turn> this turn · <session> session`, with a `~` on every estimate (Barq's own, or a figure Mizan marks `cost_estimated`), so an estimate never passes for a bill. Token counts appear only when Mizan reports them (`input_tokens` and `output_tokens`, top level or under `usage`); a zero is shown as nothing. The daemon logs the field names of Mizan's final frame, never their values, at `RUST_LOG=barq_bridge=debug`.

### MCP Tool-List SHA-256 Pinning (`barq_bridge`)
- Configured MCP servers (from `.barq/bridge.json`) are probed via `probe-mcp` or `/probe-mcp`.
- `compute_tools_digest` canonicalizes each tool's `name`, `description`, and sorted `inputSchema` JSON keys, sorts tools by name, and computes a SHA-256 digest.
- `DigestPinStore` persists server digests to `.barq/mcp-pins.json`. On first probe, a server receives `PinVerdict::PinnedNew`; on subsequent probes, any silent tool-definition mutation (rug-pull) triggers `PinVerdict::Tampered` and `ManagedServerStatus::Tampered` / `BridgeError::ToolTamperingDetected`.

### ForgeKit command profile (`barq_forge`, command palette)
- `barq.forgekit_skill_profile` picks what the palette lists: `core-10` (default: preflight, impact, verify, precommit, recall, remember, handoff, decide, doctor, route, catalog), `all` (every non-Labs command) or `custom` (core-10 plus `barq.forgekit_skills_enabled` overrides, e.g. `{ "ledger": true, "doctor": false }`). Labs commands still need `barq.forgekit_labs_enabled`.
- A command outside the profile is hidden from search, but typing its full name (`forge ledger query`) still lists and runs it, so a hidden command is never a dead end.
- The core list is `CORE_COMMANDS` in `registry.rs`; a test fails if the bundled ForgeKit drops or renames one. The per-command override map is JSON-only for now (UI toggles arrive with the settings codegen, P1-6). Not built here: the skill browser panel and running a skill or crew preset, which need live Mizan turns.

## `barq-v*` Release Flow

Barq release tags use the `barq-v*` prefix (rather than `v*`) so they do not collide with upstream Zed `v0.*` / `v1.*` tags.

1. Pushing a tag matching `barq-v*` (e.g., `barq-v0.1.0`) triggers `.github/workflows/barq-release.yml`.
2. **`verify-gate`:** Runs `cargo test` across `barq_memory`, `barq_bridge`, `barq_worktree`, `barq_router`, `barq_harness`, `barq_codegraph`, `barq_sandbox`, and `barq_ui`, followed by `./script/check-licenses`.
3. **`build-release`:** Builds `barq-daemon`, `barq-cli`, and `barq` across:
   - `aarch64-apple-darwin` -> `Barq-aarch64-apple-darwin.dmg`
   - `x86_64-apple-darwin` -> `Barq-x86_64-apple-darwin.dmg`
   - `x86_64-unknown-linux-gnu` -> `barq-x86_64-unknown-linux-gnu.tar.gz`
   - `x86_64-pc-windows-msvc` -> `barq-x86_64-pc-windows-msvc.zip`
4. **`publish-release`:** Runs when `startsWith(github.ref, 'refs/tags/barq-v')`, generates `SHA256SUMS.txt`, and publishes all archives and `.sha256` checksums to the GitHub Release.
5. `packaging/homebrew/barq.rb` references `https://github.com/CodeWithJuber/barq/releases/download/barq-v#{version}/Barq-#{arch}.dmg` and installs `Barq.app` plus `barq` (`barq-cli`) and `barq-daemon` binaries.
