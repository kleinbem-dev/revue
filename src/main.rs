use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use tracing::info;

use revue::{config, db, mcp, reviewer, server, synthesizer};

#[derive(Parser, Debug)]
#[command(
    name = "revue",
    about = "Self-hosted, forge-agnostic AI code review engine with multi-provider cascade (Gemini, Claude, Ollama)",
    version
)]
struct Cli {
    /// Explicit path to configuration file (defaults to .revue.yaml or revue.yaml)
    #[arg(short, long, global = true)]
    config: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Initialize a new .revue.yaml configuration file in the current directory
    Init {
        /// Overwrite existing config file if present
        #[arg(short, long)]
        force: bool,
    },

    /// Review a local git / jj diff
    Diff {
        /// Base revision to compare against (e.g. main, HEAD~1)
        #[arg(default_value = "main")]
        base: String,

        /// Output format: markdown or json
        #[arg(short, long, default_value = "markdown")]
        format: String,
    },

    /// Review a Pull Request on Forgejo or GitHub
    Pr {
        /// Pull request index / number
        index: u64,

        /// Forge repository (e.g. owner/repo)
        #[arg(short, long)]
        repo: Option<String>,

        /// Dry run: print review comments to terminal instead of posting
        #[arg(short, long)]
        dry_run: bool,
    },

    /// Run the webhook daemon for Forgejo and GitHub
    Daemon {
        /// Address to bind the HTTP webhook listener (overrides server.bind; defaults to 127.0.0.1:8383)
        #[arg(short, long)]
        listen: Option<String>,

        /// File containing the webhook HMAC secret for signature verification
        /// (alternatively set REVUE_WEBHOOK_SECRET or forge.webhook_secret in config)
        #[arg(long, env = "REVUE_WEBHOOK_SECRET_FILE")]
        webhook_secret_file: Option<PathBuf>,

        /// File containing the API key for authenticating /api routes
        /// (alternatively set REVUE_API_KEY or server.api_key in config)
        #[arg(long, env = "REVUE_API_KEY_FILE")]
        api_key_file: Option<PathBuf>,

        /// Allow unauthenticated webhooks (insecure testing mode only)
        #[arg(long, default_value_t = false)]
        insecure_webhooks: bool,

        /// Directory containing static web dashboard assets (defaults to ./web/build)
        #[arg(long, env = "REVUE_STATIC_DIR")]
        static_dir: Option<String>,

        /// Database URL without embedded credentials (e.g. sqlite:///path/to/revue.db).
        /// For credential-bearing URLs (such as PostgreSQL with a password), set DATABASE_URL instead.
        #[arg(long)]
        database_url: Option<String>,
    },

    /// Run as an MCP (Model Context Protocol) stdio server for AI coding agents
    Mcp,

    /// Synthesize a Semgrep rule from a code review finding (AI-Learns-Once)
    LearnRule {
        /// Target repository (e.g. owner/repo)
        #[arg(short, long)]
        repo: String,

        /// File path where the finding occurred
        #[arg(short, long)]
        file: String,

        /// Finding title
        #[arg(short, long)]
        title: String,

        /// Finding comment/explanation
        #[arg(long)]
        comment: String,

        /// Relevant code snippet
        #[arg(short, long)]
        snippet: Option<String>,

        /// Do not append to .semgrep/learned-rules.yaml; print to stdout only
        #[arg(long)]
        no_commit: bool,
    },
}

/// Resolves `path`, registers both the configured path and its canonical target in the
/// sandbox hide list, and reads the exact canonical target so startup symlink rotation
/// cannot leave the loaded secret unprotected.
fn load_and_hide_secret_file(path: &Path, flag: &str) -> Result<String> {
    let resolved = std::fs::canonicalize(path)
        .with_context(|| format!("Failed to resolve {flag} '{}'", path.display()))?;
    revue::sandbox::add_hidden_path(path);
    revue::sandbox::add_hidden_path(&resolved);
    read_secret_file(&resolved, flag)
}

fn read_secret_file(path: &Path, flag: &str) -> Result<String> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read {flag} '{}'", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("{flag} '{}' is empty", path.display());
    }
    Ok(trimmed.to_string())
}

/// Entry point for the revue CLI and daemon.
#[tokio::main]
async fn main() -> Result<()> {
    // Keep stdout clean for `revue mcp` JSON-RPC frames and `--format json` output.
    // Respect `NO_COLOR` (https://no-color.org) even when stderr is a terminal.
    let use_ansi = std::io::stderr().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        // No colour codes in the journal or a redirected log.
        .with_ansi(use_ansi)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "revue=info,nix_revue=info,tower_http=info".into()),
        )
        .init();

    let cli = Cli::parse();
    revue::sandbox::set_config_path(cli.config.as_deref());
    if let Err(e) = revue::sandbox::harden_process() {
        tracing::warn!("Failed to harden process (PR_SET_DUMPABLE=0): {e}");
    }

    match cli.command {
        Commands::Init { force } => {
            let target = Path::new(".revue.yaml");
            if target.exists() && !force {
                eprintln!(".revue.yaml already exists. Use --force to overwrite.");
                return Ok(());
            }
            std::fs::write(target, config::RevueConfig::default_yaml_template())?;
            println!("Created .revue.yaml with default configuration.");
        }
        Commands::Diff { base, format } => {
            reviewer::run_diff_review(&base, &format, cli.config.as_deref()).await?;
        }
        Commands::Pr {
            index,
            repo,
            dry_run,
        } => {
            let db_url = crate::db::default_database_url();
            revue::sandbox::set_database_url(&db_url);
            let db = crate::db::DbPool::connect(&db_url).await.ok();
            reviewer::run_pr_review(
                index,
                repo.as_deref(),
                dry_run,
                cli.config.as_deref(),
                db.as_ref(),
            )
            .await?;
        }
        Commands::Daemon {
            listen,
            webhook_secret_file,
            api_key_file,
            insecure_webhooks,
            static_dir,
            database_url,
        } => {
            if let Some(url) = database_url.as_deref()
                && db::url_has_credentials(url)
            {
                anyhow::bail!(
                    "Refusing credential-bearing --database-url on the command line (visible via /proc/<pid>/cmdline); pass it via the DATABASE_URL environment variable instead."
                );
            }
            let webhook_secret = webhook_secret_file
                .as_deref()
                .map(|p| load_and_hide_secret_file(p, "--webhook-secret-file"))
                .transpose()?;
            let api_key = api_key_file
                .as_deref()
                .map(|p| load_and_hide_secret_file(p, "--api-key-file"))
                .transpose()?;
            info!("Starting revue daemon");
            server::run_daemon(
                listen.as_deref(),
                cli.config.as_deref(),
                webhook_secret.as_deref(),
                static_dir.as_deref(),
                database_url.as_deref(),
                api_key.as_deref(),
                insecure_webhooks,
            )
            .await?;
        }
        Commands::Mcp => {
            mcp::run_mcp_server(cli.config.as_deref()).await?;
        }
        Commands::LearnRule {
            repo,
            file,
            title,
            comment,
            snippet,
            no_commit,
        } => {
            let config = config::RevueConfig::find_and_load(cli.config.as_deref())?;
            let chain = reviewer::build_provider_chain(&config);
            let req = synthesizer::RuleSynthesizeRequest {
                repo,
                file,
                line: None,
                title,
                comment,
                snippet,
                commit: !no_commit,
            };
            let resp = synthesizer::synthesize_rule(req, &chain).await;
            if resp.success {
                println!("=== Synthesized Semgrep Rule: {} ===", resp.rule_id);
                println!("{}", resp.yaml);
                if let Some(path) = resp.saved_path {
                    println!("\nPersisted rule to {}", path);
                }
            } else {
                eprintln!(
                    "Failed to synthesize valid Semgrep rule: {}",
                    resp.error
                        .unwrap_or_else(|| "Unknown validation error".to_string())
                );
                std::process::exit(1);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_has_no_conflicting_flags() {
        Cli::command().debug_assert();
    }

    #[test]
    fn daemon_cli_rejects_inline_secret_flags() {
        assert!(Cli::try_parse_from(["revue", "daemon", "--api-key", "secret"]).is_err());
        assert!(Cli::try_parse_from(["revue", "daemon", "--webhook-secret", "secret"]).is_err());
    }

    #[test]
    fn read_secret_file_trims_and_rejects_blank() {
        let dir = revue::providers::cli::EmptyDir::new("revue-secret-file").unwrap();
        let good = dir.path().join("good");
        std::fs::write(&good, "my-secret\n").unwrap();
        assert_eq!(
            read_secret_file(&good, "--api-key-file").unwrap(),
            "my-secret"
        );

        let blank = dir.path().join("blank");
        std::fs::write(&blank, "   \n\t").unwrap();
        assert!(read_secret_file(&blank, "--api-key-file").is_err());
        assert!(read_secret_file(&dir.path().join("missing"), "--api-key-file").is_err());
    }
}
