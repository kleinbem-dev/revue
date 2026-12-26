//! Core review pipeline orchestration, response parsing, and CLI/PR entry points.

pub mod prompts;
pub mod semgrep;

pub use prompts::{
    JudgePromptContext, generate_pass1_detective_prompt, generate_pass2_judge_prompt,
    generate_single_pass_prompt, load_repo_guidelines,
};
pub use semgrep::{
    SemgrepExtra, SemgrepOutput, SemgrepPosition, SemgrepResult, merge_pass0_findings,
    parse_semgrep_results, run_semgrep_pass0,
};

use crate::config::RevueConfig;
use crate::db::FindingFeedback;
use crate::diff::ParsedDiff;
use crate::forges::{
    DiscussionComment, Forge, InlineReviewComment, PrMetadata, forgejo::ForgejoClient,
    github::GitHubClient,
};
use crate::providers::{
    Provider, ProviderChain, antigravity::AntigravityCliProvider, claude::ClaudeCliProvider,
    gemini::GeminiProvider, openai_compat::OpenAiCompatProvider,
};
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;
use tracing::info;

fn deserialize_summary<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        Str(String),
        Vec(Vec<String>),
    }

    match StringOrVec::deserialize(deserializer)? {
        StringOrVec::Str(s) => Ok(s),
        StringOrVec::Vec(items) => Ok(items
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.starts_with("- ") || s.starts_with("* ") {
                    s
                } else {
                    format!("- {s}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")),
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ReviewOutput {
    #[serde(deserialize_with = "deserialize_summary")]
    pub summary: String,
    #[serde(default)]
    pub issues: Vec<ReviewIssue>,
}

/// An actionable finding or recommendation produced during code review.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewIssue {
    pub file: String,
    pub line: u64,
    #[serde(default = "default_severity")]
    pub severity: String,
    pub title: String,
    pub comment: String,
    pub suggestion: Option<String>,
    #[serde(default)]
    pub confidence: Option<u8>,
}

/// The verified execution output of the review pipeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewExecutionResult {
    pub summary: String,
    pub issues: Vec<ReviewIssue>,
    pub provider_used: String,
    pub pass1_candidates: usize,
    pub pass2_verified: usize,
    pub duration_ms: u64,
    #[serde(skip)]
    pub db_persisted: bool,
}

/// Context passed into [`execute_review_pipeline`].
#[derive(Debug, Default)]
pub struct PipelineContext<'a> {
    pub false_positives: &'a [FindingFeedback],
    pub repo_path: Option<&'a Path>,
    pub trusted_rules_root: Option<&'a Path>,
    pub intent: Option<&'a PrMetadata>,
    pub existing_comments: &'a [DiscussionComment],
}

fn default_severity() -> String {
    "warning".to_string()
}

/// Summary when no changed file is left to review; no model is called then.
pub const NO_REVIEWABLE_CHANGES: &str = "No reviewable text changes: every changed file is binary, a pure rename or mode change, or matches review.ignore.";

/// Constructs the prioritized provider cascade from configuration.
pub fn build_provider_chain(config: &RevueConfig) -> ProviderChain {
    let mut providers: Vec<Box<dyn Provider>> = Vec::new();

    for name in &config.providers.cascade {
        match name.as_str() {
            "antigravity" | "gemini-cli" | "antigravity-cli" => {
                providers.push(Box::new(AntigravityCliProvider::new()));
            }
            "mesh-llm" | "mesh" => {
                let unload_url = config
                    .providers
                    .vram_handoff_unload_url
                    .clone()
                    .or_else(|| {
                        config.providers.mesh_llm_unload_after_review.then(|| {
                            OpenAiCompatProvider::derive_unload_url(&config.providers.mesh_llm_url)
                        })
                    });
                providers.push(Box::new(
                    OpenAiCompatProvider::mesh_llm(
                        config.providers.mesh_llm_url.clone(),
                        config.providers.mesh_llm_model.clone(),
                    )
                    .with_unload_url(unload_url),
                ));
            }
            "claude" | "claude-cli" => {
                providers.push(Box::new(ClaudeCliProvider::new(
                    config.providers.claude_model.clone(),
                )));
            }
            "gemini" | "gemini-api" => {
                if let Ok(gemini) = GeminiProvider::new(config.providers.gemini_model.clone()) {
                    providers.push(Box::new(gemini));
                } else {
                    tracing::debug!(
                        "Gemini API skipped (no GEMINI_API_KEY / GOOGLE_API_KEY found)"
                    );
                }
            }
            "ollama" => {
                providers.push(Box::new(OpenAiCompatProvider::ollama(
                    config.providers.ollama_url.clone(),
                    config.providers.ollama_model.clone(),
                )));
            }
            "openai" | "openai-compat" => {
                providers.push(Box::new(OpenAiCompatProvider::new(
                    "OpenAI-Compatible API".to_string(),
                    config.providers.openai_url.clone(),
                    config.providers.openai_model.clone(),
                    std::env::var("OPENAI_API_KEY").ok(),
                )));
            }
            _ => tracing::warn!("Unknown provider in cascade: {}", name),
        }
    }

    ProviderChain::new(providers)
}

/// Determines whether a repository review targets a Forgejo/Gitea instance rather than GitHub.
pub fn is_forgejo_target(config: &RevueConfig, repo: &str) -> bool {
    match config.forge.r#type.trim().to_lowercase().as_str() {
        "forgejo" | "gitea" => true,
        "github" => false,
        _ => {
            let url = config.forge.url.trim();
            let url_is_non_github = !url.is_empty()
                && reqwest::Url::parse(url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
                    .map(|h| h != "github.com" && !h.ends_with(".github.com"))
                    .unwrap_or_else(|| !url.contains("github.com"));
            let host = repo
                .split('/')
                .next()
                .filter(|_| repo.matches('/').count() >= 2)
                .unwrap_or("");
            url_is_non_github || host.starts_with("git.") || host.starts_with("forgejo.")
        }
    }
}

/// Filters candidate issues based on confidence threshold (>= 8) and minimum severity.
fn filter_issues(issues: &mut Vec<ReviewIssue>, config: &RevueConfig) {
    // 1. Enforce confidence threshold >= 8. Missing confidence defaults to 0 (reject).
    issues.retain(|i| i.confidence.unwrap_or(0) >= 8);

    // 2. Enforce min_severity threshold
    fn severity_rank(sev: &str) -> u8 {
        match sev.to_lowercase().as_str() {
            "security" | "critical" => 4,
            "bug" | "error" => 3,
            "performance" | "warning" => 2,
            "info" | "style" => 1,
            _ => 2,
        }
    }
    let min_rank = severity_rank(&config.review.min_severity);
    issues.retain(|i| severity_rank(&i.severity) >= min_rank);
}

/// Executes the multi-pass review pipeline against the given parsed diff.
pub async fn execute_review_pipeline(
    diff: &ParsedDiff,
    config: &RevueConfig,
    chain: &ProviderChain,
    ctx: &PipelineContext<'_>,
) -> Result<ReviewExecutionResult> {
    let result = execute_review_pipeline_inner(diff, config, chain, ctx).await;
    chain.release_vram().await;
    result
}

async fn execute_review_pipeline_inner(
    diff: &ParsedDiff,
    config: &RevueConfig,
    chain: &ProviderChain,
    ctx: &PipelineContext<'_>,
) -> Result<ReviewExecutionResult> {
    let start_time = std::time::Instant::now();
    let pass0_issues = if config.review.semgrep {
        info!("Executing Review Pass 0 (Semgrep AST scan)...");
        run_semgrep_pass0(diff, config, ctx.repo_path, ctx.trusted_rules_root).await
    } else {
        Vec::new()
    };
    if !pass0_issues.is_empty() {
        info!(
            "Pass 0 detected {} deterministic AST finding(s)",
            pass0_issues.len()
        );
    }

    let repo_guidelines =
        load_repo_guidelines(ctx.repo_path, ctx.trusted_rules_root, ctx.intent.is_some());
    if let Some(ref g) = repo_guidelines {
        info!(
            "Loaded repository guidelines ({} bytes) into review prompt",
            g.len()
        );
    }

    // Suppress any Pass 0 AST finding that engineers previously dismissed as a false positive.
    let active_pass0: Vec<ReviewIssue> = pass0_issues
        .into_iter()
        .filter(|issue| {
            !ctx.false_positives
                .iter()
                .any(|fp| fp.file_path == issue.file && fp.issue_title == issue.title)
        })
        .collect();

    if !config.review.two_pass {
        info!("Running single-pass review pipeline");
        let prompt = generate_single_pass_prompt(
            diff,
            config,
            &active_pass0,
            ctx.intent,
            repo_guidelines.as_deref(),
        );
        let (mut parsed, prov) = chain
            .complete_and_parse_with_fallback(&prompt, parse_review_response)
            .await?;
        merge_pass0_findings(&mut parsed, active_pass0);
        let raw_count = parsed.issues.len();
        filter_issues(&mut parsed.issues, config);
        let duration_ms = start_time.elapsed().as_millis() as u64;
        let count = parsed.issues.len();
        return Ok(ReviewExecutionResult {
            summary: parsed.summary,
            issues: parsed.issues,
            provider_used: prov,
            pass1_candidates: raw_count,
            pass2_verified: count,
            duration_ms,
            db_persisted: false,
        });
    }

    info!("Executing Review Pass 1 (Detective - broad anomaly discovery)...");
    let pass1_prompt = generate_pass1_detective_prompt(
        diff,
        config,
        &active_pass0,
        ctx.intent,
        repo_guidelines.as_deref(),
    );
    let (pass1_candidates, provider_name) = chain.complete_with_fallback(&pass1_prompt).await?;
    let candidates_count = pass1_candidates
        .lines()
        .filter(|l| l.starts_with("- ") || l.starts_with("* "))
        .count()
        + active_pass0.len();

    info!("Executing Review Pass 2 (Judge - verification & confidence filtering)...");
    let judge_ctx = JudgePromptContext {
        false_positives: ctx.false_positives,
        pass0_findings: &active_pass0,
        intent: ctx.intent,
        comments: ctx.existing_comments,
        repo_guidelines: repo_guidelines.as_deref(),
    };
    let pass2_prompt = generate_pass2_judge_prompt(diff, config, &pass1_candidates, &judge_ctx);
    let (mut review, pass2_provider) = chain
        .complete_and_parse_with_fallback(&pass2_prompt, parse_review_response)
        .await?;
    let used_provider = if pass2_provider == provider_name {
        provider_name
    } else {
        format!("{} -> {}", provider_name, pass2_provider)
    };
    filter_issues(&mut review.issues, config);

    let duration_ms = start_time.elapsed().as_millis() as u64;
    let verified_count = review.issues.len();

    Ok(ReviewExecutionResult {
        summary: review.summary,
        issues: review.issues,
        provider_used: used_provider,
        pass1_candidates: candidates_count,
        pass2_verified: verified_count,
        duration_ms,
        db_persisted: false,
    })
}

/// Extracts the most likely JSON object payload from LLM output.
fn extract_json_payload(raw: &str) -> &str {
    let trimmed = raw.trim();

    // 1. Check for markdown code fences (```json ... ``` or ``` ... ```)
    if let Some(start_idx) = trimmed.find("```") {
        let after_fence = &trimmed[start_idx + 3..];
        let content_start = if let Some(stripped) = after_fence.strip_prefix("json") {
            stripped
        } else {
            after_fence
        };
        if let Some(end_idx) = content_start.rfind("```") {
            let inner = content_start[..end_idx].trim();
            if inner.starts_with('{') {
                return inner;
            }
        }
    }

    // 2. Fall back to finding the outermost '{' and '}'
    if let (Some(first_brace), Some(last_brace)) = (trimmed.find('{'), trimmed.rfind('}'))
        && first_brace < last_brace
    {
        return trimmed[first_brace..=last_brace].trim();
    }

    trimmed
}

/// Parses the LLM's completion output into structured review output.
pub fn parse_review_response(raw: &str) -> Result<ReviewOutput> {
    let json_str = extract_json_payload(raw);
    if let Ok(review) = serde_json::from_str::<ReviewOutput>(json_str) {
        return Ok(review);
    }

    // Try each fenced block in raw if an earlier non-JSON fence caused extraction failure
    let mut fences = raw.split("```");
    fences.next();
    while let (Some(block), Some(_)) = (fences.next(), fences.next()) {
        let block_clean = block.strip_prefix("json").unwrap_or(block).trim();
        if let Ok(review) = serde_json::from_str::<ReviewOutput>(block_clean) {
            return Ok(review);
        }
    }

    serde_json::from_str(json_str).with_context(|| {
        let preview = if raw.len() > 200 {
            let cut = raw
                .char_indices()
                .nth(200)
                .map(|(i, _)| i)
                .unwrap_or(raw.len());
            format!("{}... (truncated, total {} bytes)", &raw[..cut], raw.len())
        } else {
            raw.to_string()
        };
        format!("Failed to parse LLM JSON: {}", preview)
    })
}

/// Fetches uncommitted local git or Jujutsu diff against base.
fn fetch_local_diff(base: &str) -> Result<String> {
    if let Ok(output) = Command::new("git").args(["diff", base]).output()
        && output.status.success()
    {
        let s = String::from_utf8_lossy(&output.stdout).to_string();
        if !s.trim().is_empty() {
            return Ok(s);
        }
    }

    let jj_range = format!("{}..@", base);
    if let Ok(output) = Command::new("jj")
        .args(["diff", "--git", "-r", &jj_range])
        .output()
        && output.status.success()
    {
        let s = String::from_utf8_lossy(&output.stdout).to_string();
        if !s.trim().is_empty() {
            return Ok(s);
        }
    }

    Ok(String::new())
}

/// Execute two-pass review directly on a raw diff string. Used by CLI and MCP server.
pub async fn review_diff_content(
    raw_diff: &str,
    config_path: Option<&str>,
) -> Result<(ReviewOutput, String)> {
    crate::sandbox::set_config_path(config_path);
    let config = RevueConfig::find_and_load(config_path)?;
    let mut parsed = ParsedDiff::parse(raw_diff)?;
    parsed.apply_filters(&config.review.ignore);
    if parsed.files.is_empty() {
        return Ok((
            ReviewOutput {
                summary: NO_REVIEWABLE_CHANGES.to_string(),
                issues: Vec::new(),
            },
            "none".to_string(),
        ));
    }
    let chain = build_provider_chain(&config);
    let res =
        execute_review_pipeline(&parsed, &config, &chain, &PipelineContext::default()).await?;
    Ok((
        ReviewOutput {
            summary: res.summary,
            issues: res.issues,
        },
        res.provider_used,
    ))
}

/// Why no review ran, as the same JSON shape a review produces when JSON was asked for.
fn without_review_output(format: &str, message: &str) -> Result<String> {
    if format != "json" {
        return Ok(message.to_string());
    }
    let res = ReviewExecutionResult {
        summary: message.to_string(),
        issues: Vec::new(),
        provider_used: "none".to_string(),
        pass1_candidates: 0,
        pass2_verified: 0,
        duration_ms: 0,
        db_persisted: false,
    };
    Ok(serde_json::to_string_pretty(&res)?)
}

fn print_without_review(format: &str, message: &str) -> Result<()> {
    println!("{}", without_review_output(format, message)?);
    Ok(())
}

/// Runs a code review on local working copy diff against the specified base.
pub async fn run_diff_review(base: &str, format: &str, config_path: Option<&str>) -> Result<()> {
    crate::sandbox::set_config_path(config_path);
    let config = RevueConfig::find_and_load(config_path)?;
    info!("Running local diff review against '{}'", base);

    let raw_diff = fetch_local_diff(base)?;
    if raw_diff.trim().is_empty() {
        return print_without_review(
            format,
            &format!(
                "No changes detected between working copy and '{}' (checked git and jj).",
                base
            ),
        );
    }

    let mut parsed = ParsedDiff::parse(&raw_diff)?;
    if parsed.files.is_empty() {
        return print_without_review(
            format,
            "No reviewable text changes: only binary files, renames or mode changes.",
        );
    }
    parsed.apply_filters(&config.review.ignore);

    if parsed.files.is_empty() {
        return print_without_review(
            format,
            "All changed files were ignored by review.ignore rules.",
        );
    }

    parsed.enrich_with_disk_context(None);

    let chain = build_provider_chain(&config);
    let here = Path::new(".");
    let res = execute_review_pipeline(
        &parsed,
        &config,
        &chain,
        &PipelineContext {
            repo_path: Some(here),
            trusted_rules_root: Some(here),
            ..Default::default()
        },
    )
    .await?;

    if format == "json" {
        println!("{}", serde_json::to_string_pretty(&res)?);
    } else {
        println!(
            "\n## 🔍 Revue Code Analysis (`{}`) — Local Diff against `{}`\n",
            res.provider_used, base
        );
        println!("{}\n", res.summary);

        if res.issues.is_empty() {
            println!("🎉 **No issues found! Everything looks clean.**");
        } else {
            println!("### Findings ({}):", res.issues.len());
            for issue in &res.issues {
                println!(
                    "- **[{}] `{}:{}`** - **{}**\n  {}\n",
                    issue.severity.to_uppercase(),
                    issue.file,
                    issue.line,
                    issue.title,
                    issue.comment
                );
                if let Some(sugg) = &issue.suggestion {
                    println!("  ```suggestion\n  {}\n  ```\n", sugg.trim());
                }
            }
        }
    }

    Ok(())
}

/// Stores a finished review so the dashboard lists it once it leaves the in-memory running set.
/// Returns `true` when the row was saved to the database.
async fn persist_review(
    db: Option<&crate::db::DbPool>,
    repo: &str,
    index: u64,
    metadata: &PrMetadata,
    res: &ReviewExecutionResult,
) -> bool {
    let Some(pool) = db else { return false };
    let findings_json = serde_json::to_string(&res.issues).unwrap_or_else(|_| "[]".to_string());
    let rec = crate::db::NewReviewRecord {
        repo,
        pr_number: index as i64,
        title: &metadata.title,
        author: &metadata.author,
        status: "completed",
        provider_used: &res.provider_used,
        pass1: res.pass1_candidates as i64,
        pass2: res.pass1_candidates.saturating_sub(res.pass2_verified) as i64,
        verified: res.pass2_verified as i64,
        cost_saved: 0.0,
        duration_ms: res.duration_ms as i64,
        summary: &res.summary,
        findings_json: &findings_json,
    };
    match pool.record_review(&rec).await {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!("Failed to persist review for {} #{}: {}", repo, index, e);
            false
        }
    }
}

/// The forge client for `repo`, with its token from config or environment.
fn build_forge(config: &RevueConfig, repo: &str) -> Result<Box<dyn Forge>> {
    let forge_type = config.forge.r#type.trim().to_ascii_lowercase();

    if is_forgejo_target(config, repo) {
        let token = config
            .forge
            .forgejo_token
            .clone()
            .or_else(|| std::env::var("FORGEJO_TOKEN").ok())
            .or_else(|| {
                if forge_type == "forgejo" || forge_type == "gitea" {
                    config.forge.token.clone()
                } else {
                    None
                }
            });
        Ok(Box::new(ForgejoClient::new(
            config.forge.url.clone(),
            token,
        )?))
    } else {
        let token = config
            .forge
            .github_token
            .clone()
            .or_else(|| std::env::var("GITHUB_TOKEN").ok())
            .or_else(|| {
                if forge_type == "github" {
                    config.forge.token.clone()
                } else {
                    None
                }
            });
        Ok(Box::new(GitHubClient::new(token)?))
    }
}

/// Body of the note a PR gets when a review attempt failed on every provider.
/// Provider errors stay in the daemon log: they can quote CLI output and local paths.
pub fn review_unavailable_notice(index: u64) -> String {
    format!(
        "<!-- revue-ai-generated:v1 -->\n## ⚠️ Revue could not review this push\n\nThis review attempt on #{index} did **not** complete: every provider in the cascade failed, so it checked nothing. The reasons are in the daemon log and on the dashboard. Push again or trigger a review once a provider is back.\n\n<sub>{}</sub>",
        concat!("Revue v", env!("CARGO_PKG_VERSION")),
    )
}

/// Tells the PR that a review did not happen, so a provider outage is not mistaken for a clean review.
pub async fn post_review_unavailable_notice(
    index: u64,
    repo: &str,
    config_path: Option<&str>,
) -> Result<()> {
    let config = RevueConfig::find_and_load(config_path)?;
    let forge = build_forge(&config, repo)?;
    forge
        .post_review(repo, index, &review_unavailable_notice(index), &[])
        .await
}

/// Executes end-to-end pull request review with PR intent, ephemeral tree binding, and persistence.
pub async fn run_pr_review(
    index: u64,
    repo_arg: Option<&str>,
    dry_run: bool,
    config_path: Option<&str>,
    db: Option<&crate::db::DbPool>,
) -> Result<ReviewExecutionResult> {
    run_pr_review_with_feedback(index, repo_arg, dry_run, config_path, db, &[]).await
}

/// Executes end-to-end pull request review, using `fallback_false_positives` when `db` is absent.
pub async fn run_pr_review_with_feedback(
    index: u64,
    repo_arg: Option<&str>,
    dry_run: bool,
    config_path: Option<&str>,
    db: Option<&crate::db::DbPool>,
    fallback_false_positives: &[FindingFeedback],
) -> Result<ReviewExecutionResult> {
    crate::sandbox::set_config_path(config_path);
    let config = RevueConfig::find_and_load(config_path)?;
    let repo = repo_arg.ok_or_else(|| anyhow!("--repo is required for PR review"))?;

    let is_forgejo = is_forgejo_target(&config, repo);
    let forge = build_forge(&config, repo)?;

    info!("Fetching PR #{} metadata and intent for {}", index, repo);
    let mut metadata = forge
        .fetch_pr_metadata(repo, index)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(
                "Failed to fetch PR metadata (intent will be omitted): {}",
                e
            );
            PrMetadata {
                title: format!("PR #{}", index),
                ..Default::default()
            }
        });
    if metadata.repo.is_empty() {
        metadata.repo = repo.to_string();
    }
    if metadata.pr_number == 0 {
        metadata.pr_number = index;
    }

    info!("Fetching PR #{} diff for {}", index, repo);
    let raw_diff = forge.fetch_pr_diff(repo, index).await?;
    if !metadata.head_sha.is_empty()
        && let Ok(after) = forge.fetch_pr_metadata(repo, index).await
        && !after.head_sha.is_empty()
        && after.head_sha != metadata.head_sha
    {
        return Err(anyhow!(
            "PR #{} head moved from {} to {} during fetch; rerun the review",
            index,
            metadata.head_sha,
            after.head_sha
        ));
    }
    let mut parsed = ParsedDiff::parse(&raw_diff)?;
    parsed.apply_filters(&config.review.ignore);
    if parsed.files.is_empty() {
        info!(
            "PR #{} has no reviewable text changes; skipping the model and the post",
            index
        );
        let mut res = ReviewExecutionResult {
            summary: NO_REVIEWABLE_CHANGES.to_string(),
            issues: Vec::new(),
            provider_used: "none".to_string(),
            pass1_candidates: 0,
            pass2_verified: 0,
            duration_ms: 0,
            db_persisted: false,
        };
        res.db_persisted = persist_review(db, repo, index, &metadata, &res).await;
        return Ok(res);
    }

    let tree_guard = if !metadata.head_sha.is_empty() {
        let git_token = forge.git_token(repo).await;
        let fallback_clone_url = if is_forgejo {
            let base = config.forge.url.trim().trim_end_matches('/');
            if base.is_empty() {
                None
            } else {
                Some(format!("{}/{}.git", base, repo))
            }
        } else {
            Some(format!("https://github.com/{}.git", repo))
        };
        let git_auth_origin = forge.git_auth_origin();
        crate::tree::EphemeralTreeGuard::prepare_with_origin(
            repo,
            &metadata.head_sha,
            Some(index),
            git_token.as_deref(),
            git_auth_origin.as_deref(),
            fallback_clone_url.as_deref(),
        )
        .await
    } else {
        None
    };

    let local_checkout = if let Some(guard) = &tree_guard {
        Some(guard.as_ref())
    } else {
        tracing::debug!(
            "No ephemeral tree available for '{}' at head SHA '{}'; reviewing bare diff without AST scan",
            repo,
            metadata.head_sha
        );
        None
    };

    if let Some(path) = local_checkout {
        parsed.enrich_with_disk_context(Some(path));
    }

    let false_positives = if let Some(pool) = db {
        pool.get_false_positives(repo, 20).await.unwrap_or_default()
    } else {
        fallback_false_positives.to_vec()
    };

    info!("Fetching PR #{} comments and threads for {}", index, repo);
    let existing_comments = forge
        .fetch_pr_comments(repo, index)
        .await
        .unwrap_or_default();

    let host_repo = crate::tree::resolve_repo_root(repo);
    let chain = build_provider_chain(&config);
    let mut res = execute_review_pipeline(
        &parsed,
        &config,
        &chain,
        &PipelineContext {
            false_positives: &false_positives,
            repo_path: local_checkout,
            trusted_rules_root: host_repo.as_deref(),
            intent: Some(&metadata),
            existing_comments: &existing_comments,
        },
    )
    .await?;

    let mut inline_comments = Vec::new();
    for issue in &res.issues {
        let target_line = if parsed.is_added_line(&issue.file, issue.line) {
            Some(issue.line)
        } else if let Some(fallback) = parsed.find_first_added_line_in_range(
            &issue.file,
            issue.line.saturating_sub(3),
            issue.line + 3,
        ) {
            Some(fallback)
        } else if parsed.is_valid_line(&issue.file, issue.line) {
            Some(issue.line)
        } else {
            None
        };

        if let Some(line) = target_line {
            let body = if let Some(sugg) = &issue.suggestion {
                format!(
                    "**{}**: {}\n\n```suggestion\n{}\n```",
                    issue.title,
                    issue.comment,
                    sugg.trim()
                )
            } else {
                format!("**{}**: {}", issue.title, issue.comment)
            };

            inline_comments.push(InlineReviewComment {
                path: issue.file.clone(),
                line,
                body,
            });
        }
    }

    let pipeline_desc = if config.review.semgrep {
        "Pass 0 (Semgrep AST) → Pass 1 (Detective) → Pass 2 (Judge)"
    } else {
        "Pass 1 (Detective) → Pass 2 (Judge)"
    };

    let head_sha_display = if metadata.head_sha.is_empty() {
        "unknown"
    } else {
        &metadata.head_sha[..metadata.head_sha.len().min(8)]
    };

    let summary_text = if config.review.summary && !res.summary.trim().is_empty() {
        format!("{}\n\n", res.summary.trim())
    } else {
        String::new()
    };

    let base_ref_display = if metadata.base_ref.is_empty() {
        String::new()
    } else {
        format!("- **Base Branch:** `{}`\n", metadata.base_ref)
    };

    let head_ref_display = if metadata.head_ref.is_empty() {
        String::new()
    } else {
        format!("- **Source Branch:** `{}`\n", metadata.head_ref)
    };

    let summary = format!(
        "<!-- revue-ai-generated:v1 -->\n## 🔍 Revue Code Analysis (`{}`) — {} #{}\n\n{}---\n<details>\n<summary><b>📋 Verification & Review Details</b></summary>\n\n- **Repository:** `{}`\n- **Pull Request:** #{}\n{}{}- **Target Head:** `{}`\n- **Inspected Files:** {}\n- **Actionable Issues Flagged:** {}\n- **Review Pipeline:** {}\n- **Engine:** {}\n</details>",
        res.provider_used,
        repo,
        index,
        summary_text,
        repo,
        index,
        base_ref_display,
        head_ref_display,
        head_sha_display,
        parsed.files.len(),
        inline_comments.len(),
        pipeline_desc,
        concat!("Revue v", env!("CARGO_PKG_VERSION")),
    );

    if dry_run {
        println!("{}", summary);
        for c in &inline_comments {
            println!("- {}:{} -> {}", c.path, c.line, c.body);
        }
    } else {
        forge
            .post_review(repo, index, &summary, &inline_comments)
            .await?;
    }

    res.db_persisted = persist_review(db, repo, index, &metadata, &res).await;

    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_review_markdown_fences() {
        let raw_with_fences = r#"```json
{
  "summary": "Added a new greeting function",
  "issues": [
    {
      "file": "src/main.rs",
      "line": 42,
      "severity": "bug",
      "title": "Unwrap panic",
      "comment": "This may unwrap on None",
      "suggestion": "if let Some(x) = opt { ... }"
    }
  ]
}
```"#;

        let output = parse_review_response(raw_with_fences).expect("Should parse markdown fences");
        assert_eq!(output.summary, "Added a new greeting function");
        assert_eq!(output.issues.len(), 1);
        assert_eq!(output.issues[0].file, "src/main.rs");
        assert_eq!(output.issues[0].line, 42);
        assert_eq!(output.issues[0].severity, "bug");
        assert!(output.issues[0].suggestion.is_some());
    }

    #[test]
    fn unavailable_notice_is_marked_and_does_not_summon_revue() {
        let notice = review_unavailable_notice(42);
        assert!(notice.starts_with("<!-- revue-ai-generated:v1 -->"));
        assert!(notice.contains("#42"));
        assert!(notice.contains("attempt on #42 did **not** complete"));
        assert!(!notice.contains("@revue"));
    }

    #[test]
    fn test_parse_review_raw_json() {
        let raw = r#"{"summary": "No changes", "issues": []}"#;
        let output = parse_review_response(raw).expect("Should parse raw json");
        assert_eq!(output.summary, "No changes");
        assert!(output.issues.is_empty());
    }

    #[test]
    fn test_parse_review_array_summary() {
        let raw = r#"```json
{
  "summary": [
    "Switches `revue.env` to GitHub App auth.",
    "- Adds `pkgs.openssl` to `PATH`."
  ],
  "issues": []
}
```"#;
        let output = parse_review_response(raw).expect("Should parse array summary");
        assert_eq!(
            output.summary,
            "- Switches `revue.env` to GitHub App auth.\n- Adds `pkgs.openssl` to `PATH`."
        );
        assert!(output.issues.is_empty());
    }

    #[test]
    fn test_filter_issues_confidence_and_severity() {
        let mut config = RevueConfig::default();
        config.review.min_severity = "warning".to_string();

        let mut issues = vec![
            ReviewIssue {
                file: "a.rs".to_string(),
                line: 1,
                severity: "info".to_string(),
                title: "Style note".to_string(),
                comment: "Consider renaming".to_string(),
                suggestion: None,
                confidence: Some(9),
            },
            ReviewIssue {
                file: "b.rs".to_string(),
                line: 2,
                severity: "bug".to_string(),
                title: "Low confidence bug".to_string(),
                comment: "Might fail".to_string(),
                suggestion: None,
                confidence: Some(6),
            },
            ReviewIssue {
                file: "c.rs".to_string(),
                line: 3,
                severity: "warning".to_string(),
                title: "Valid warning".to_string(),
                comment: "Resource leak".to_string(),
                suggestion: None,
                confidence: Some(8),
            },
            ReviewIssue {
                file: "d.rs".to_string(),
                line: 4,
                severity: "security".to_string(),
                title: "Critical vulnerability".to_string(),
                comment: "SQL Injection".to_string(),
                suggestion: None,
                confidence: Some(10),
            },
            ReviewIssue {
                file: "e.rs".to_string(),
                line: 5,
                severity: "bug".to_string(),
                title: "Missing confidence bug".to_string(),
                comment: "Null dereference".to_string(),
                suggestion: None,
                confidence: None,
            },
        ];

        filter_issues(&mut issues, &config);
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].title, "Valid warning");
        assert_eq!(issues[1].title, "Critical vulnerability");
    }

    #[test]
    fn test_parse_review_response_surrounded_by_prose() {
        let output = r#"
Here is my full review of the submitted changes:

```json
{
  "summary": "Looks good overall.",
  "issues": [
    {
      "file": "src/main.rs",
      "line": 42,
      "severity": "bug",
      "confidence": 9,
      "title": "Off-by-one error",
      "comment": "Loop index overflows length by 1",
      "suggestion": null
    }
  ]
}
```

Let me know if you need any follow-up adjustments!
"#;
        let parsed = parse_review_response(output).unwrap();
        assert_eq!(parsed.summary, "Looks good overall.");
        assert_eq!(parsed.issues.len(), 1);
        assert_eq!(parsed.issues[0].file, "src/main.rs");
        assert_eq!(parsed.issues[0].line, 42);
        assert_eq!(parsed.issues[0].confidence, Some(9));
    }

    #[test]
    fn test_parse_review_response_bare_braces() {
        let output = r#"
The analysis produced the following report:
{
  "summary": "Direct json.",
  "issues": []
}
Hope this helps!
"#;
        let parsed = parse_review_response(output).unwrap();
        assert_eq!(parsed.summary, "Direct json.");
        assert!(parsed.issues.is_empty());
    }

    #[test]
    fn test_parse_review_response_error_truncation() {
        let huge_garbage = "A".repeat(1000);
        let err = parse_review_response(&huge_garbage).unwrap_err();
        let err_msg = err.to_string();
        assert!(err_msg.contains("Failed to parse LLM JSON:"));
        assert!(err_msg.contains("truncated, total 1000 bytes"));
        assert!(!err_msg.contains(&huge_garbage));
    }

    #[test]
    fn test_parse_review_response_with_earlier_non_json_code_block() {
        let output = r#"
Here is some example code:
```rust
fn example() {
    println!("hello");
}
```

And here is the JSON review output:
```json
{
  "summary": "Example works fine.",
  "issues": []
}
```
"#;
        let parsed = parse_review_response(output).unwrap();
        assert_eq!(parsed.summary, "Example works fine.");
        assert!(parsed.issues.is_empty());
    }

    #[tokio::test]
    async fn test_review_without_reviewable_files_skips_the_model() {
        let binary_only = "diff --git a/logo.png b/logo.png\nindex 1..2 100644\nBinary files a/logo.png and b/logo.png differ\n";
        let (out, provider) = review_diff_content(binary_only, None).await.unwrap();
        assert_eq!(provider, "none");
        assert_eq!(out.summary, NO_REVIEWABLE_CHANGES);
        assert!(out.issues.is_empty());
    }

    #[test]
    fn test_no_review_output_is_json_when_asked() {
        let json = without_review_output("json", "nothing to review").unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["summary"], "nothing to review");
        assert_eq!(v["provider_used"], "none");
        assert!(v["issues"].as_array().unwrap().is_empty());
        assert_eq!(
            without_review_output("markdown", "nothing to review").unwrap(),
            "nothing to review"
        );
    }

    #[tokio::test]
    async fn test_empty_review_is_persisted() {
        let db = crate::db::DbPool::connect("sqlite::memory:").await.unwrap();
        let meta = PrMetadata {
            title: "chore: bump logo".to_string(),
            author: "alice".to_string(),
            ..Default::default()
        };
        let res = ReviewExecutionResult {
            summary: NO_REVIEWABLE_CHANGES.to_string(),
            issues: Vec::new(),
            provider_used: "none".to_string(),
            pass1_candidates: 0,
            pass2_verified: 0,
            duration_ms: 0,
            db_persisted: false,
        };
        assert!(persist_review(Some(&db), "owner/repo", 7, &meta, &res).await);
        let recent = db.list_recent_reviews(10).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].summary, NO_REVIEWABLE_CHANGES);
    }

    #[tokio::test]
    async fn test_review_diff_content_applies_review_ignore_before_provider() {
        let dir = crate::providers::cli::EmptyDir::new("revue-mcp-ignore").unwrap();
        let cfg_path = dir.path().join("revue.yaml");
        std::fs::write(
            &cfg_path,
            "providers:\n  cascade: []\nreview:\n  ignore:\n    - \"private/**\"\n",
        )
        .unwrap();
        let diff = "--- a/private/notes.txt\n+++ b/private/notes.txt\n@@ -1 +1 @@\n-old\n+new\n";
        let (output, provider) = review_diff_content(diff, cfg_path.to_str())
            .await
            .expect("ignored diff should short-circuit before provider invocation");
        assert_eq!(provider, "none");
        assert_eq!(output.summary, NO_REVIEWABLE_CHANGES);
        assert!(output.issues.is_empty());
    }

    #[test]
    fn test_is_forgejo_target_detection() {
        let mut cfg = RevueConfig::default();
        cfg.forge.url.clear();
        assert!(!is_forgejo_target(&cfg, "owner/repo"));
        assert!(is_forgejo_target(&cfg, "git.example.com/owner/repo"));

        cfg.forge.url = "https://git.example.com".to_string();
        assert!(is_forgejo_target(&cfg, "owner/repo"));

        cfg.forge.r#type = "github".to_string();
        assert!(!is_forgejo_target(&cfg, "owner/repo"));

        cfg.forge.r#type = "gitea".to_string();
        cfg.forge.url.clear();
        assert!(is_forgejo_target(&cfg, "owner/repo"));
    }
}
