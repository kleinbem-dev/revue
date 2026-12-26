default:
    @just --list

# Run all local checks matching CI (nix lint, rust fmt/clippy/test, web test/check)
check: check-nix check-rust check-web

# Check Nix formatting, static analysis, and dead code
check-nix:
    nixfmt --check flake.nix nix/package.nix nix/module.nix
    statix check .
    deadnix --fail flake.nix nix

# Check Rust formatting, clippy (warnings denied), and unit/integration tests
check-rust:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test --all-targets

# Check web dashboard unit tests and Svelte/TypeScript diagnostics
check-web:
    cd web && npm test && npm run check

# Run all unit tests and offline replay benchmarks
test:
    cargo test --all-targets

# Run the deterministic evaluation benchmark suite with scorecard output (offline, 0 tokens)
eval:
    cargo test --test eval_benchmark -- test_eval_benchmark_pipeline_replay_scorecard --nocapture

# Run the live evaluation benchmark against local Ollama ($0 cost, requires running Ollama)
eval-local:
    cargo test --test eval_benchmark -- test_eval_live_ollama_benchmark --nocapture --ignored
