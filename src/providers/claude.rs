use super::{Provider, cli};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use tokio::process::Command;

/// The review prompt carries untrusted PR content, so the CLI gets no tools, no MCP
/// servers and no user settings (hooks): it can only answer in text.
const ARGS: &[&str] = &[
    "-p",
    "--tools",
    "",
    "--strict-mcp-config",
    "--setting-sources",
    "project",
    "--no-session-persistence",
];

pub struct ClaudeCliProvider {
    bin_path: String,
    model: Option<String>,
}

impl ClaudeCliProvider {
    pub fn new(model: Option<String>) -> Self {
        let bin_path = std::env::var("CLAUDE_BIN").unwrap_or_else(|_| "claude".to_string());
        Self { bin_path, model }
    }
}

impl Default for ClaudeCliProvider {
    fn default() -> Self {
        Self::new(None)
    }
}

#[async_trait]
impl Provider for ClaudeCliProvider {
    fn name(&self) -> &str {
        "Claude Code (Subscription)"
    }

    async fn complete(&self, prompt: &str) -> Result<String> {
        // Empty cwd: no project settings or CLAUDE.md. Prompt on stdin: no E2BIG.
        let workdir = cli::EmptyDir::new("revue-claude")?;
        let mut cmd = Command::new(cli::resolve_program(&self.bin_path));
        cmd.args(ARGS).current_dir(workdir.path());
        crate::sandbox::confine(&mut cmd, crate::sandbox::Tool::Claude)?;
        if let Some(model) = &self.model {
            cmd.args(["--model", model]);
        }
        let what = format!("claude CLI at '{}'", self.bin_path);
        let output = cli::run(cmd, Some(prompt), cli::cli_timeout(), &what).await?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        if !output.status.success() {
            let combined = format!("{}\n{}", stderr, stdout);
            if combined.contains("usage limit")
                || combined.contains("rate limit")
                || combined.contains("overloaded")
            {
                return Err(anyhow!("Claude usage limit detected: {}", combined.trim()));
            }
            return Err(anyhow!(
                "Claude CLI exited with code {:?}: {}",
                output.status.code(),
                cli::failure_detail(&stdout, &stderr)
            ));
        }

        Ok(stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::ARGS;

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_run_reports_the_reason_from_stdout() {
        use super::{ClaudeCliProvider, Provider, cli};
        use std::os::unix::fs::PermissionsExt;

        let dir = cli::EmptyDir::new("revue-claude-test").unwrap();
        let fake_bin = dir.path().join("fake-claude.sh");
        std::fs::write(
            &fake_bin,
            "#!/bin/sh\necho 'Warning: this sign-in ends soon.' >&2\necho 'Invalid API key - please run /login'\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let provider = ClaudeCliProvider {
            bin_path: fake_bin.to_string_lossy().to_string(),
            model: None,
        };
        let err = provider.complete("review").await.unwrap_err().to_string();
        assert!(err.contains("Invalid API key"), "{err}");
        assert!(err.contains("sign-in ends soon"), "{err}");
    }

    #[test]
    fn claude_runs_without_tools_mcp_or_user_settings() {
        let at = |flag: &str| ARGS.iter().position(|a| *a == flag).expect(flag);
        assert_eq!(ARGS[at("--tools") + 1], "");
        assert_eq!(ARGS[at("--setting-sources") + 1], "project");
        assert!(ARGS.contains(&"--strict-mcp-config"));
        // The prompt goes on stdin, never into argv.
        assert_eq!(ARGS[0], "-p");
        assert_eq!(ARGS.iter().filter(|a| !a.starts_with('-')).count(), 2);
    }
}
