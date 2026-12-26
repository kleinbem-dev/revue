use anyhow::Result;
use async_trait::async_trait;
use revue::config::RevueConfig;
use revue::db::FindingFeedback;
use revue::diff::ParsedDiff;
use revue::forges::PrMetadata;
use revue::providers::{Provider, ProviderChain};
use revue::reviewer::{PipelineContext, execute_review_pipeline, parse_review_response};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Labelled ground truth review evaluation fixture.
#[derive(Debug, Clone, Deserialize)]
struct EvalFixture {
    id: String,
    name: String,
    description: String,
    diff: String,
    expected_type: String, // "true_positive", "false_positive_trap", "intent_violation"
    #[serde(default)]
    expected_file: String,
    #[serde(default)]
    expected_min_severity: Option<String>,
    #[serde(default)]
    expected_lines: Vec<u64>,
    #[serde(default)]
    expected_keywords: Vec<String>,
    #[serde(default)]
    expected_dismissal: bool,
    #[serde(default)]
    intent: Option<PrMetadata>,
    #[serde(default)]
    detective_response: Option<String>,
    #[serde(default)]
    judge_response: Option<String>,
}

fn severity_rank(sev: &str) -> Option<u8> {
    match sev.to_lowercase().as_str() {
        "security" | "critical" => Some(4),
        "bug" | "error" => Some(3),
        "performance" | "warning" => Some(2),
        "info" | "style" => Some(1),
        _ => None,
    }
}

fn qualifying_target_issues<'a>(
    issues: &'a [revue::reviewer::ReviewIssue],
    fixture: &EvalFixture,
) -> Vec<&'a revue::reviewer::ReviewIssue> {
    let min_rank = fixture
        .expected_min_severity
        .as_deref()
        .map(|s| severity_rank(s).unwrap_or_else(|| panic!("unknown expected_min_severity `{s}`")))
        .unwrap_or(1);
    issues
        .iter()
        .filter(|i| {
            if i.file != fixture.expected_file || severity_rank(&i.severity).unwrap_or(0) < min_rank
            {
                return false;
            }
            if !fixture.expected_lines.is_empty()
                && !fixture
                    .expected_lines
                    .iter()
                    .any(|&line| i.line.abs_diff(line) <= 5)
            {
                return false;
            }
            if !fixture.expected_keywords.is_empty() {
                let text = format!("{} {}", i.title, i.comment).to_ascii_lowercase();
                if !fixture
                    .expected_keywords
                    .iter()
                    .any(|kw| text.contains(&kw.to_ascii_lowercase()))
                {
                    return false;
                }
            }
            true
        })
        .collect()
}

fn build_openai_models_health_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim_end_matches('/');
    let base = trimmed
        .strip_suffix("/chat/completions")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    }
}

fn validate_live_eval_endpoint(endpoint: &str, api_key: Option<&str>) -> Result<()> {
    let parsed = reqwest::Url::parse(endpoint)
        .map_err(|e| anyhow::anyhow!("Invalid evaluation endpoint URL '{endpoint}': {e}"))?;
    if api_key.is_some_and(|k| !k.trim().is_empty()) && parsed.scheme() != "https" {
        anyhow::bail!(
            "Refusing to send API key over non-HTTPS evaluation endpoint '{endpoint}'; use https:// or omit the API key for uncredentialled local inference"
        );
    }
    Ok(())
}

fn load_eval_fixtures() -> Vec<EvalFixture> {
    let fixtures_dir = Path::new("tests/fixtures/eval");
    assert!(fixtures_dir.exists(), "eval fixtures directory must exist");

    let mut paths: Vec<_> = fs::read_dir(fixtures_dir)
        .expect("failed to read fixtures directory")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    paths.sort();

    paths
        .into_iter()
        .map(|path| {
            let content = fs::read_to_string(&path).expect("readable fixture file");
            serde_json::from_str(&content)
                .unwrap_or_else(|e| panic!("invalid fixture JSON in {}: {e}", path.display()))
        })
        .collect()
}

/// Recorded replay provider that responds deterministically to Detective and Judge prompts without network or token costs.
struct ReplayProvider {
    fixture: EvalFixture,
    calls: Arc<Mutex<Vec<String>>>,
    prompts: Arc<Mutex<Vec<String>>>,
}

impl ReplayProvider {
    /// Constructs a deterministic replay provider for the specified fixture.
    fn new(
        fixture: EvalFixture,
        calls: Arc<Mutex<Vec<String>>>,
        prompts: Arc<Mutex<Vec<String>>>,
    ) -> Self {
        Self {
            fixture,
            calls,
            prompts,
        }
    }
}

#[async_trait]
impl Provider for ReplayProvider {
    /// Returns the provider name identifier.
    fn name(&self) -> &str {
        "ReplayProvider"
    }

    /// Dispatches prompt completion to mock responses based on Pass 1 detective or Pass 2 judge prompt signatures.
    async fn complete(&self, prompt: &str) -> Result<String> {
        self.prompts.lock().await.push(prompt.to_string());
        let mut calls = self.calls.lock().await;

        // Pass 1 prompt generated by `revue::reviewer::generate_pass1_detective_prompt`
        if prompt.contains("PASS 1: Broad Defect Discovery") {
            calls.push("detective".to_string());
            if let Some(ref resp) = self.fixture.detective_response {
                return Ok(resp.clone());
            }
            return Ok(format!(
                "- In `{}`: Potential anomaly detected according to fixture rules.",
                self.fixture.expected_file
            ));
        }

        // Pass 2 prompt generated by `revue::reviewer::generate_pass2_judge_prompt`
        if prompt.contains("OUTPUT FORMAT:") || prompt.contains("VERIFICATION GUIDELINES:") {
            calls.push("judge".to_string());
            if let Some(ref resp) = self.fixture.judge_response {
                return Ok(resp.clone());
            }
            anyhow::bail!(
                "eval fixture `{}` is missing a recorded `judge_response`",
                self.fixture.id
            );
        }

        // Single pass default
        calls.push("single_pass".to_string());
        Ok(r#"{"summary": "No issues", "issues": []}"#.to_string())
    }
}

/// Verifies that all ground-truth fixtures in `tests/fixtures/eval/` parse, cover the fleet stack,
/// and have diff-grounded Judge findings.
#[test]
fn test_eval_benchmark_fixtures_load_and_parse() {
    let fixtures = load_eval_fixtures();
    assert!(
        fixtures.len() >= 12,
        "expected at least 12 benchmark fixtures, found {}",
        fixtures.len()
    );

    let mut seen_ids = HashSet::new();
    let mut has_rust = false;
    let mut has_nix = false;
    let mut has_svelte = false;

    for fixture in &fixtures {
        assert!(!fixture.id.is_empty());
        assert!(
            seen_ids.insert(fixture.id.clone()),
            "duplicate fixture id: {}",
            fixture.id
        );
        assert!(!fixture.name.is_empty());
        assert!(!fixture.description.is_empty());
        assert!(!fixture.diff.is_empty());
        assert!(
            matches!(
                fixture.expected_type.as_str(),
                "true_positive" | "false_positive_trap" | "intent_violation"
            ),
            "unexpected expected_type `{}` in {}",
            fixture.expected_type,
            fixture.id
        );

        let parsed = ParsedDiff::parse(&fixture.diff).expect("diff must parse cleanly");
        assert!(
            !parsed.files.is_empty(),
            "parsed files should not be empty for {}",
            fixture.id
        );

        if fixture.expected_file.ends_with(".rs") {
            has_rust = true;
        } else if fixture.expected_file.ends_with(".nix") {
            has_nix = true;
        } else if fixture.expected_file.ends_with(".svelte") {
            has_svelte = true;
        }

        if !fixture.expected_file.is_empty() {
            assert!(
                parsed
                    .files
                    .iter()
                    .any(|f| f.new_path == fixture.expected_file),
                "fixture {} expected file {} in diff",
                fixture.id,
                fixture.expected_file
            );
        }

        if let Some(ref min_sev) = fixture.expected_min_severity {
            assert!(
                severity_rank(min_sev).is_some(),
                "fixture {} has unknown expected_min_severity `{min_sev}`",
                fixture.id
            );
        }

        let judge_raw = fixture.judge_response.as_deref().unwrap_or_else(|| {
            panic!(
                "fixture {} must include a recorded judge_response",
                fixture.id
            )
        });
        let output = parse_review_response(judge_raw).unwrap_or_else(|e| {
            panic!("fixture {} has unparseable judge_response: {e}", fixture.id)
        });
        for issue in &output.issues {
            let file_patch = parsed
                .files
                .iter()
                .find(|f| f.new_path == issue.file)
                .unwrap_or_else(|| {
                    panic!(
                        "fixture {} judge issue file `{}` not present in parsed diff",
                        fixture.id, issue.file
                    )
                });
            assert!(
                file_patch.valid_lines.contains(&issue.line),
                "fixture {} judge issue line {} is not in valid_lines {:?} for {}",
                fixture.id,
                issue.line,
                file_patch.valid_lines,
                issue.file
            );
        }

        let is_trap = fixture.expected_type == "false_positive_trap" || fixture.expected_dismissal;
        if !is_trap {
            assert!(
                !fixture.expected_lines.is_empty() && !fixture.expected_keywords.is_empty(),
                "fixture {} must declare expected_lines and expected_keywords to match the seeded defect",
                fixture.id
            );
        }
    }

    assert!(has_rust, "eval suite must include Rust fixtures");
    assert!(has_nix, "eval suite must include Nix fixtures");
    assert!(has_svelte, "eval suite must include Svelte fixtures");
}

/// Runs the deterministic offline replay benchmark measuring recall, trap rejection, severity floor, and precision.
#[tokio::test]
async fn test_eval_benchmark_pipeline_replay_scorecard() {
    let fixtures = load_eval_fixtures();

    let mut total_true_positives = 0;
    let mut detected_true_positives = 0;
    let mut total_traps = 0;
    let mut rejected_traps = 0;
    let mut true_positive_findings = 0;
    let mut total_verified_findings = 0;

    println!("\n======================= REVUE EVALUATION HARNESS =======================");
    println!("Executing offline deterministic replay benchmark (0 tokens consumed)...\n");

    for fixture in fixtures {
        let diff = ParsedDiff::parse(&fixture.diff).expect("parseable diff");
        let mut config = RevueConfig::default();
        config.review.semgrep = false; // Isolated LLM cascade testing
        config.review.two_pass = true;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let replay = Box::new(ReplayProvider::new(
            fixture.clone(),
            calls.clone(),
            prompts.clone(),
        ));
        let chain = ProviderChain::new(vec![replay]);

        let result = execute_review_pipeline(
            &diff,
            &config,
            &chain,
            &PipelineContext {
                intent: fixture.intent.as_ref(),
                ..Default::default()
            },
        )
        .await
        .expect("pipeline execution succeeded");

        assert_eq!(
            *calls.lock().await,
            vec!["detective".to_string(), "judge".to_string()],
            "fixture {} must execute both detective and judge passes",
            fixture.id
        );

        if let Some(ref intent) = fixture.intent {
            let captured = prompts.lock().await;
            assert!(
                captured.iter().all(|p| p.contains(&intent.title)),
                "fixture {} PR intent title must be injected into both Pass 1 and Pass 2 prompts",
                fixture.id
            );
        }

        let is_trap = fixture.expected_type == "false_positive_trap" || fixture.expected_dismissal;
        total_verified_findings += result.issues.len();

        if is_trap {
            total_traps += 1;
            let dismissed = result.issues.is_empty();
            if dismissed {
                rejected_traps += 1;
                println!(
                    "  ✔ [TRAP DISMISSED]  {:<38} -> 0 issues (correctly suppressed)",
                    fixture.id
                );
            } else {
                println!(
                    "  ❌ [TRAP LEAKED]     {:<38} -> {} issues flagged (false positive!)",
                    fixture.id,
                    result.issues.len()
                );
            }
        } else {
            total_true_positives += 1;
            let qualifying_issues = qualifying_target_issues(&result.issues, &fixture);
            true_positive_findings += qualifying_issues.len();
            if let Some(top_issue) = qualifying_issues.first() {
                detected_true_positives += 1;
                println!(
                    "  ✔ [BUG CAUGHT]      {:<38} -> {} [{}] (conf: {})",
                    fixture.id,
                    top_issue.title,
                    top_issue.severity,
                    top_issue.confidence.unwrap_or(0)
                );
            } else {
                println!(
                    "  ❌ [BUG MISSED]      {:<38} -> 0 qualifying findings on target file",
                    fixture.id
                );
            }
        }
    }

    let recall = if total_true_positives > 0 {
        (detected_true_positives as f64 / total_true_positives as f64) * 100.0
    } else {
        100.0
    };

    let trap_rejection = if total_traps > 0 {
        (rejected_traps as f64 / total_traps as f64) * 100.0
    } else {
        100.0
    };

    let precision = if total_verified_findings > 0 {
        (true_positive_findings as f64 / total_verified_findings as f64) * 100.0
    } else {
        100.0
    };

    println!("\n----------------------- EVALUATION SCORECARD -----------------------");
    println!("  True Positive Bugs Evaluated:  {}", total_true_positives);
    println!("  False-Positive Traps Tested:   {}", total_traps);
    println!(
        "  Recall (Bug Detection):        {:.1}% ({}/{})",
        recall, detected_true_positives, total_true_positives
    );
    println!(
        "  Trap Rejection (Adversarial):  {:.1}% ({}/{})",
        trap_rejection, rejected_traps, total_traps
    );
    println!("  Precision:                     {:.1}%", precision);
    println!("  Token Cost:                    $0.00 (Deterministic Replay)");
    println!("====================================================================\n");

    assert_eq!(recall, 100.0, "Recall must be 100% on replay benchmark");
    assert_eq!(
        trap_rejection, 100.0,
        "Trap rejection must be 100% on replay benchmark"
    );
    assert_eq!(
        precision, 100.0,
        "Precision must be 100% on replay benchmark"
    );
}

/// Proves that the pipeline's confidence (>= 8) and min_severity gates drop low-signal Judge output.
#[tokio::test]
async fn test_eval_confidence_and_severity_gates_drop_noise() {
    let fixture = EvalFixture {
        id: "synthetic-noise-gate".to_string(),
        name: "Noise gate test".to_string(),
        description: "Ensures confidence < 8 and severity below min_severity are filtered".to_string(),
        diff: "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,0 +1,3 @@\n+pub fn run(x: i32) -> i32 {\n+    x + 1\n+}\n".to_string(),
        expected_type: "true_positive".to_string(),
        expected_file: "src/lib.rs".to_string(),
        expected_min_severity: Some("warning".to_string()),
        expected_lines: vec![2],
        expected_keywords: vec!["verified defect".to_string()],
        expected_dismissal: false,
        intent: None,
        detective_response: Some("- In `src/lib.rs`: three candidate findings.".to_string()),
        judge_response: Some(
            r#"```json
{
  "summary": "Mixed signal findings",
  "issues": [
    {
      "file": "src/lib.rs",
      "line": 1,
      "severity": "critical",
      "title": "Low-confidence speculation",
      "comment": "Speculative concern below confidence 8.",
      "confidence": 7
    },
    {
      "file": "src/lib.rs",
      "line": 2,
      "severity": "info",
      "title": "Stylistic nit",
      "comment": "Below min_severity=warning.",
      "confidence": 10
    },
    {
      "file": "src/lib.rs",
      "line": 2,
      "severity": "error",
      "title": "Verified defect",
      "comment": "High confidence and above min_severity.",
      "confidence": 9
    }
  ]
}
```"#
                .to_string(),
        ),
    };

    let diff = ParsedDiff::parse(&fixture.diff).expect("parseable diff");
    let mut config = RevueConfig::default();
    config.review.semgrep = false;
    config.review.two_pass = true;
    config.review.min_severity = "warning".to_string();

    let calls = Arc::new(Mutex::new(Vec::new()));
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let chain = ProviderChain::new(vec![Box::new(ReplayProvider::new(fixture, calls, prompts))]);

    let result = execute_review_pipeline(&diff, &config, &chain, &PipelineContext::default())
        .await
        .expect("pipeline execution succeeded");

    assert_eq!(result.issues.len(), 1);
    assert_eq!(result.issues[0].title, "Verified defect");
}

/// Proves that previously dismissed false positives reach the Pass 2 Judge prompt.
#[tokio::test]
async fn test_eval_false_positive_memory_reaches_judge_prompt() {
    let fixture = load_eval_fixtures()
        .into_iter()
        .find(|f| f.id == "eval-02-intentional-sha256")
        .expect("eval-02 fixture exists");

    let diff = ParsedDiff::parse(&fixture.diff).expect("parseable diff");
    let mut config = RevueConfig::default();
    config.review.semgrep = false;
    config.review.two_pass = true;

    let dismissed = vec![FindingFeedback {
        id: 1,
        repo: "kleinbem-dev/revue".to_string(),
        file_path: "src/cache.rs".to_string(),
        issue_title: "SHA-256 hash flagged as weak password hashing".to_string(),
        feedback_type: "false_positive".to_string(),
        reason: Some("Used only as a content digest, not a password KDF".to_string()),
        created_at: "2026-12-26T00:00:00+00:00".to_string(),
    }];

    let calls = Arc::new(Mutex::new(Vec::new()));
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let chain = ProviderChain::new(vec![Box::new(ReplayProvider::new(
        fixture,
        calls,
        prompts.clone(),
    ))]);

    let result = execute_review_pipeline(
        &diff,
        &config,
        &chain,
        &PipelineContext {
            false_positives: &dismissed,
            ..Default::default()
        },
    )
    .await
    .expect("pipeline execution succeeded");

    assert!(result.issues.is_empty());
    let captured = prompts.lock().await;
    assert_eq!(captured.len(), 2, "expected Pass 1 and Pass 2 prompts");
    let judge_prompt = &captured[1];
    assert!(judge_prompt.contains("src/cache.rs"));
    assert!(judge_prompt.contains("SHA-256 hash flagged as weak password hashing"));
    assert!(judge_prompt.contains("Used only as a content digest, not a password KDF"));
}

#[tokio::test]
async fn test_eval_harness_rejects_missing_judge_unrelated_findings_and_insecure_endpoints() {
    // Missing judge_response must fail explicitly instead of manufacturing a pass.
    let missing_judge = EvalFixture {
        id: "synthetic-missing-judge".to_string(),
        name: "Missing judge".to_string(),
        description: "No recording".to_string(),
        diff: "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,0 +1,1 @@\n+fn f() {}\n".to_string(),
        expected_type: "true_positive".to_string(),
        expected_file: "src/lib.rs".to_string(),
        expected_min_severity: Some("warning".to_string()),
        expected_lines: vec![1],
        expected_keywords: vec!["defect".to_string()],
        expected_dismissal: false,
        intent: None,
        detective_response: Some("- candidate".to_string()),
        judge_response: None,
    };
    let replay = ReplayProvider::new(
        missing_judge.clone(),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    assert!(
        replay
            .complete("VERIFICATION GUIDELINES: judge")
            .await
            .is_err()
    );

    // An unrelated finding on expected_file must not qualify as catching the seeded defect.
    let unrelated = revue::reviewer::ReviewIssue {
        file: "src/lib.rs".to_string(),
        line: 1,
        severity: "critical".to_string(),
        title: "Unrelated naming concern".to_string(),
        comment: "Consider renaming f".to_string(),
        suggestion: None,
        confidence: Some(9),
    };
    assert!(qualifying_target_issues(&[unrelated], &missing_judge).is_empty());

    // Full completion URLs must normalize cleanly to /v1/models.
    assert_eq!(
        build_openai_models_health_url("https://api.example.com/v1/chat/completions"),
        "https://api.example.com/v1/models"
    );
    assert_eq!(
        build_openai_models_health_url("https://api.example.com/v1/"),
        "https://api.example.com/v1/models"
    );
    assert_eq!(
        build_openai_models_health_url("http://127.0.0.1:8080"),
        "http://127.0.0.1:8080/v1/models"
    );

    // Credentialled plain HTTP endpoints must be rejected before any request is sent.
    assert!(validate_live_eval_endpoint("http://api.example.com/v1", Some("sk-secret")).is_err());
    assert!(validate_live_eval_endpoint("https://api.example.com/v1", Some("sk-secret")).is_ok());
    assert!(validate_live_eval_endpoint("http://127.0.0.1:11434", None).is_ok());
}

/// Live local LLM evaluation test against Ollama or an explicitly opted-in OpenAI-compatible endpoint.
/// Run on-demand via `cargo test --test eval_benchmark -- test_eval_live_ollama_benchmark --nocapture --ignored`
/// or `just eval-local`.
/// Configure with `EVAL_API_URL` + `EVAL_MODEL` (explicit remote opt-in), or `OLLAMA_URL` + `OLLAMA_MODEL`.
#[tokio::test]
#[ignore]
async fn test_eval_live_ollama_benchmark() {
    let openai_url = std::env::var("EVAL_API_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());

    let (provider_label, health_url, endpoint, model, use_ollama) = if let Some(url) = openai_url {
        let model = std::env::var("EVAL_MODEL")
            .or_else(|_| std::env::var("OPENAI_MODEL"))
            .unwrap_or_else(|_| "qwen2.5-coder:14b".to_string());
        let health = build_openai_models_health_url(&url);
        ("OpenAI-compatible endpoint", health, url, model, false)
    } else {
        let url =
            std::env::var("OLLAMA_URL").unwrap_or_else(|_| "http://127.0.0.1:11434".to_string());
        let model = std::env::var("OLLAMA_MODEL")
            .or_else(|_| std::env::var("EVAL_MODEL"))
            .unwrap_or_else(|_| "qwen2.5-coder:14b".to_string());
        let health = format!("{}/api/tags", url.trim_end_matches('/'));
        ("local Ollama", health, url, model, true)
    };

    let api_key = if use_ollama {
        None
    } else {
        std::env::var("EVAL_API_KEY")
            .or_else(|_| std::env::var("OPENAI_API_KEY"))
            .ok()
            .filter(|k| !k.trim().is_empty())
    };
    validate_live_eval_endpoint(&endpoint, api_key.as_deref())
        .expect("evaluation endpoint security validation failed");

    println!("Testing connectivity to {provider_label} at {endpoint} (model: {model})...");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let mut health_req = client.get(&health_url);
    if !use_ollama && let Some(ref key) = api_key {
        health_req = health_req.bearer_auth(key);
    }

    let health_check = match health_req.send().await {
        Ok(resp) => resp.error_for_status(),
        Err(e) => {
            println!(
                "  [SKIPPED] {provider_label} is unreachable at {health_url}: {e}. Skipping live benchmark cleanly."
            );
            return;
        }
    };
    if let Err(e) = health_check {
        println!(
            "  [SKIPPED] {provider_label} returned non-success status at {health_url}: {e}. Skipping live benchmark cleanly."
        );
        return;
    }

    println!("Connected to {provider_label}! Running live evaluation benchmark...");
    let fixtures = load_eval_fixtures();

    let mut true_positives = 0;
    let mut caught = 0;
    let mut traps = 0;
    let mut rejected = 0;
    let mut true_positive_findings = 0;
    let mut total_verified_findings = 0;
    let mut inference_errors = 0;

    for fixture in fixtures {
        let diff = ParsedDiff::parse(&fixture.diff).expect("parseable diff");
        let mut config = RevueConfig::default();
        config.review.two_pass = true;
        config.review.semgrep = false;

        let provider: Box<dyn Provider> = if use_ollama {
            Box::new(
                revue::providers::openai_compat::OpenAiCompatProvider::ollama(
                    endpoint.clone(),
                    model.clone(),
                ),
            )
        } else {
            Box::new(revue::providers::openai_compat::OpenAiCompatProvider::new(
                "Eval OpenAI-Compatible".to_string(),
                endpoint.clone(),
                model.clone(),
                api_key.clone(),
            ))
        };
        let chain = ProviderChain::new(vec![provider]);

        match execute_review_pipeline(
            &diff,
            &config,
            &chain,
            &PipelineContext {
                intent: fixture.intent.as_ref(),
                ..Default::default()
            },
        )
        .await
        {
            Ok(res) => {
                let is_trap =
                    fixture.expected_type == "false_positive_trap" || fixture.expected_dismissal;
                total_verified_findings += res.issues.len();
                if is_trap {
                    traps += 1;
                    if res.issues.is_empty() {
                        rejected += 1;
                        println!("  ✔ [LIVE TRAP DISMISSED] {:<38}", fixture.id);
                    } else {
                        println!(
                            "  ❌ [LIVE TRAP LEAKED]    {:<38} ({} issues)",
                            fixture.id,
                            res.issues.len()
                        );
                    }
                } else {
                    let qualifying_count = qualifying_target_issues(&res.issues, &fixture).len();
                    true_positives += 1;
                    true_positive_findings += qualifying_count;
                    if qualifying_count > 0 {
                        caught += 1;
                        println!("  ✔ [LIVE BUG CAUGHT]     {:<38}", fixture.id);
                    } else {
                        println!("  ❌ [LIVE BUG MISSED]     {:<38}", fixture.id);
                    }
                }
            }
            Err(e) => {
                inference_errors += 1;
                println!("  ⚠️ [ERROR] Live inference failed for {}: {e}", fixture.id);
            }
        }
    }

    let precision = if total_verified_findings > 0 {
        (true_positive_findings as f64 / total_verified_findings as f64) * 100.0
    } else {
        100.0
    };
    println!(
        "\nLive Evaluation completed. Bugs caught: {caught}/{true_positives}, Traps rejected: {rejected}/{traps}, Precision: {precision:.1}%, Errors: {inference_errors}"
    );
    assert_eq!(
        inference_errors, 0,
        "Expected 0 live inference errors, but encountered {inference_errors}"
    );
}
