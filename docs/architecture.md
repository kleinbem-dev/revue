# Architecture

*Accurate as of `788fbe4a` (2026-12-26).*

Revue is a single Rust binary (`revue`) with an embedded static Svelte 5 web dashboard (`web/`), packaged with Nix (`nix/package.nix`) and deployed as a systemd service (`nix/module.nix`).

## System overview

```mermaid
flowchart TD
  CLI["CLI (src/main.rs)"] --> Diff["Local diff / PR review (src/reviewer/)"]
  Webhook["GitHub / Forgejo Webhook"] --> Server["Axum Daemon (src/server/)"]
  UI["Svelte 5 Dashboard (web/)"] --> Server
  MCP["Coding Agent (stdio)"] --> McpSrv["MCP Server (src/mcp.rs)"]
  McpSrv --> Diff
  Server --> Diff
  Diff --> Context["Diff + Tree + Skills (src/diff.rs, src/tree.rs, src/skills.rs)"]
  Context --> Scrub["Secret Scrubber (src/scrubber.rs)"]
  Scrub --> Cascade["Provider Cascade (src/providers/)"]
  Cascade --> Judge["Pass 1 Detective -> Pass 2 Judge"]
  Judge --> Forges["Forge Clients (src/forges/)"]
  Server --> DB["SQLite / Postgres (src/db.rs)"]
  Cascade -.-> Sandbox["Landlock Sandbox (src/sandbox.rs)"]
```

## Components and boundaries

| Boundary | Code | Responsibility |
| --- | --- | --- |
| Entry point | `src/main.rs` | Clap subcommands (`init`, `diff`, `pr`, `daemon`, `mcp`, `learn-rule`); routes all logs to `stderr` so `stdout` stays machine-readable |
| Configuration | `src/config.rs` | Loads `.revue.yaml` / env overrides; daemon uses only its own config (`--config`), never a reviewed repo's `.revue.yaml` |
| Review pipeline | `src/reviewer/` | Orchestration (`mod.rs`), prompt building & untrusted-text containment (`prompts.rs`), and Pass 0 Semgrep AST scanning (`semgrep.rs`) |
| Providers | `src/providers/` | Multi-provider cascade with quota/error failover: `antigravity.rs`, `gemini.rs`, `claude.rs`, `openai_compat.rs`, shared CLI runner in `cli.rs` |
| Forges | `src/forges/` | Forge-agnostic PR fetch and inline comment posting: `github.rs`, `forgejo.rs`, shared trait in `mod.rs` |
| Daemon & API | `src/server/` (`mod.rs`, `auth.rs`, `handlers.rs`, `jobs.rs`, `types.rs`, `webhook.rs`) | Axum HTTP server: `/health`, `/webhook` (constant-time HMAC-SHA256 verification), `/api/*` (API-key guarded), bounded job runner, and static SPA serving |
| Persistence | `src/db.rs` | `sqlx` store supporting SQLite (default) and PostgreSQL for review history, findings, and metrics |
| Security isolation | `src/sandbox.rs`, `src/scrubber.rs` | Linux Landlock restrictions for child processes and redaction of tokens/credentials before prompts leave the host |
| Rule synthesis | `src/synthesizer.rs` | Turns verified review findings into Semgrep YAML rules (`revue learn-rule`) |
| MCP server | `src/mcp.rs` | JSON-RPC stdio server exposing local review tools to coding agents |
| Web dashboard | `web/src/` | Static SvelteKit 3 + Svelte 5 UI (`+page.svelte`, `ReviewDetail.svelte`, `BrainView.svelte`, `ConfigWizard.svelte`) built into `$out/share/revue/web` |
| Packaging & NixOS | `nix/package.nix`, `nix/module.nix`, `flake.nix` | Builds `revue` + `revue-web`, runs `daemon-smoke` and `module-settings` checks, defines `services.revue` |

## Security invariants

1. **Webhook authenticity:** `/webhook` verifies `X-Hub-Signature-256` (GitHub) or `X-Gitea-Signature` / `X-Forgejo-Signature` in constant time (`subtle` + `hmac`) unless `--insecure-webhooks` is explicitly enabled.
2. **Untrusted repository isolation:** reviewed PR diffs, comments, and repo configs are never executed or trusted as daemon config; `src/scrubber.rs` redacts secret patterns before outbound LLM calls, and `src/sandbox.rs` applies Landlock on Linux.
3. **State and secret separation:** `nix/module.nix` writes non-secret YAML `settings` to the Nix store while keeping tokens (`REVUE_WEBHOOK_SECRET`, `GITHUB_TOKEN`, `FORGEJO_TOKEN`, `REVUE_API_KEY`) strictly in `environmentFile`.
