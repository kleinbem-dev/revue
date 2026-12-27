use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use tracing::{debug, info};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevueConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub forge: ForgeConfig,
    #[serde(default)]
    pub providers: ProvidersConfig,
    #[serde(default)]
    pub review: ReviewSection,
    #[serde(default)]
    pub server: ServerConfig,
}

fn default_version() -> u32 {
    1
}

/// Server listening and authentication settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    /// Default bind address (defaults to 127.0.0.1:8383)
    #[serde(default = "default_bind_addr")]
    pub bind: String,
    /// Optional API key for authenticating /api routes (or set REVUE_API_KEY)
    #[serde(default)]
    pub api_key: Option<String>,
    /// Allow unauthenticated webhooks (insecure testing mode only)
    #[serde(default)]
    pub insecure_webhooks: bool,
    /// Allowed CORS origins
    #[serde(default)]
    pub cors_origins: Vec<String>,
}

fn default_bind_addr() -> String {
    "127.0.0.1:8383".to_string()
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: default_bind_addr(),
            api_key: std::env::var("REVUE_API_KEY").ok(),
            insecure_webhooks: false,
            cors_origins: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgeConfig {
    /// Forge type: "forgejo", "gitea", "github", or "auto"
    #[serde(default = "default_forge_type")]
    pub r#type: String,
    /// Base URL for the forge (e.g. https://git.example.com)
    #[serde(default = "default_forge_url")]
    pub url: String,
    /// Generic fallback token (overridden by forgejo_token / github_token)
    #[serde(default)]
    pub token: Option<String>,
    /// GitHub access token (overridden by GITHUB_TOKEN if empty)
    #[serde(default)]
    pub github_token: Option<String>,
    /// Forgejo access token (overridden by FORGEJO_TOKEN if empty)
    #[serde(default)]
    pub forgejo_token: Option<String>,
    /// Webhook HMAC secret for signature verification (overridden by REVUE_WEBHOOK_SECRET)
    #[serde(default)]
    pub webhook_secret: Option<String>,
}

fn default_forge_type() -> String {
    "auto".to_string()
}

fn default_forge_url() -> String {
    std::env::var("FORGEJO_URL").unwrap_or_default()
}

impl Default for ForgeConfig {
    fn default() -> Self {
        Self {
            r#type: default_forge_type(),
            url: default_forge_url(),
            token: None,
            github_token: std::env::var("GITHUB_TOKEN").ok(),
            forgejo_token: std::env::var("FORGEJO_TOKEN").ok(),
            webhook_secret: std::env::var("REVUE_WEBHOOK_SECRET").ok(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvidersConfig {
    /// Cascade failover order (e.g. ["antigravity", "mesh-llm", "gemini-api", "ollama", "claude"])
    #[serde(default = "default_cascade")]
    pub cascade: Vec<String>,
    #[serde(default = "default_mesh_llm_url")]
    pub mesh_llm_url: String,
    #[serde(default = "default_mesh_llm_model")]
    pub mesh_llm_model: String,
    /// When true, POST to `<mesh_llm_url>/unload` (or `vram_handoff_unload_url`) after
    /// completing a review via Mesh-LLM so LayerStream / Mesh-LLM immediately reclaims VRAM.
    #[serde(default = "default_mesh_llm_unload_after_review")]
    pub mesh_llm_unload_after_review: bool,
    /// Optional explicit unload webhook URL (e.g. `http://127.0.0.1:8080/v1/unload`)
    /// invoked after a Mesh-LLM review completes. Overrides the derived `/v1/unload` URL.
    #[serde(default = "default_vram_handoff_unload_url")]
    pub vram_handoff_unload_url: Option<String>,
    #[serde(default = "default_ollama_url")]
    pub ollama_url: String,
    #[serde(default = "default_ollama_model")]
    pub ollama_model: String,
    #[serde(default = "default_gemini_model")]
    pub gemini_model: String,
    #[serde(default = "default_openai_url")]
    pub openai_url: String,
    #[serde(default = "default_openai_model")]
    pub openai_model: String,
    /// `--model` for the Claude CLI (alias or full ID). Unset follows the plan's
    /// default, which changes under Revue without notice.
    #[serde(default = "default_claude_model")]
    pub claude_model: Option<String>,
}

fn default_cascade() -> Vec<String> {
    vec![
        "antigravity".to_string(),
        "mesh-llm".to_string(),
        "gemini-api".to_string(),
        "ollama".to_string(),
        "claude".to_string(),
    ]
}

fn default_mesh_llm_url() -> String {
    std::env::var("MESH_LLM_URL").unwrap_or_else(|_| "http://127.0.0.1:9337/v1".to_string())
}

fn default_mesh_llm_model() -> String {
    std::env::var("MESH_LLM_MODEL").unwrap_or_else(|_| "Qwen3-4B-Q4_K_M".to_string())
}

fn default_mesh_llm_unload_after_review() -> bool {
    std::env::var("MESH_LLM_UNLOAD_AFTER_REVIEW")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

fn default_vram_handoff_unload_url() -> Option<String> {
    std::env::var("REVUE_VRAM_UNLOAD_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn default_ollama_url() -> String {
    std::env::var("OLLAMA_URL").unwrap_or_else(|_| "http://127.0.0.1:11434".to_string())
}

fn default_ollama_model() -> String {
    std::env::var("OLLAMA_MODEL").unwrap_or_else(|_| "qwen2.5-coder:14b".to_string())
}

fn default_gemini_model() -> String {
    std::env::var("GEMINI_MODEL").unwrap_or_else(|_| "gemini-2.0-flash".to_string())
}

fn default_openai_url() -> String {
    std::env::var("OPENAI_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".to_string())
}

fn default_claude_model() -> Option<String> {
    std::env::var("REVUE_CLAUDE_MODEL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn default_openai_model() -> String {
    std::env::var("OPENAI_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string())
}

impl Default for ProvidersConfig {
    fn default() -> Self {
        Self {
            cascade: default_cascade(),
            mesh_llm_url: default_mesh_llm_url(),
            mesh_llm_model: default_mesh_llm_model(),
            mesh_llm_unload_after_review: default_mesh_llm_unload_after_review(),
            vram_handoff_unload_url: default_vram_handoff_unload_url(),
            ollama_url: default_ollama_url(),
            ollama_model: default_ollama_model(),
            gemini_model: default_gemini_model(),
            openai_url: default_openai_url(),
            openai_model: default_openai_model(),
            claude_model: default_claude_model(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewSection {
    #[serde(default = "default_tone")]
    pub tone: String,
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default = "default_min_severity")]
    pub min_severity: String,
    /// Maximum estimated tokens allowed for the diff payload in review prompts (default 24,000)
    #[serde(default = "default_max_diff_tokens")]
    pub max_diff_tokens: usize,
    #[serde(default = "default_true")]
    pub summary: bool,
    #[serde(default = "default_true")]
    pub two_pass: bool,
    #[serde(default = "default_true")]
    pub semgrep: bool,
    #[serde(default)]
    pub semgrep_config: Option<String>,
    /// Globs left out of the review. A `review` section without this key keeps
    /// the lockfile defaults; `ignore: []` reviews everything.
    #[serde(default = "default_ignore")]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub skills_dir: Option<String>,
    /// Skills to load from the skills directory, each with the path globs that
    /// activate it. No skill is added to a prompt without a rule here.
    #[serde(default)]
    pub skills: Vec<SkillRule>,
    /// Upper bound for all skill text in one prompt; skills that no longer fit are left out.
    #[serde(default = "default_max_skills_chars")]
    pub max_skills_chars: usize,
    #[serde(default)]
    pub rules: Vec<PathRule>,
}

fn default_tone() -> String {
    "Short and direct. Lead with the problem and the fix. No praise, no filler.".to_string()
}

fn default_language() -> String {
    "en-GB".to_string()
}

fn default_min_severity() -> String {
    "warning".to_string()
}

fn default_max_diff_tokens() -> usize {
    24_000
}

fn default_ignore() -> Vec<String> {
    vec![
        "**/flake.lock".to_string(),
        "**/Cargo.lock".to_string(),
        "**/package-lock.json".to_string(),
    ]
}

fn default_max_skills_chars() -> usize {
    16_000
}

fn default_true() -> bool {
    true
}

/// One skill directory name and the changed-path globs it applies to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillRule {
    pub name: String,
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathRule {
    pub path: String,
    pub instructions: String,
}

impl Default for ReviewSection {
    fn default() -> Self {
        Self {
            tone: default_tone(),
            language: default_language(),
            min_severity: default_min_severity(),
            max_diff_tokens: default_max_diff_tokens(),
            summary: true,
            two_pass: true,
            semgrep: true,
            semgrep_config: None,
            ignore: default_ignore(),
            rules: Vec::new(),
            skills_dir: None,
            skills: Vec::new(),
            max_skills_chars: default_max_skills_chars(),
        }
    }
}

impl Default for RevueConfig {
    fn default() -> Self {
        Self {
            version: 1,
            forge: ForgeConfig::default(),
            providers: ProvidersConfig::default(),
            review: ReviewSection::default(),
            server: ServerConfig::default(),
        }
    }
}

impl RevueConfig {
    /// Detect and load configuration from .revue.yaml, revue.yaml, or legacy .coderabbit.yaml
    /// Config files looked up in the working directory, in order; the last is legacy.
    pub const CANDIDATES: &[&str] = &[
        ".revue.yaml",
        "revue.yaml",
        ".revue.yml",
        ".nix-revue.yaml",
        ".coderabbit.yaml",
    ];

    pub fn find_and_load(explicit_path: Option<&str>) -> Result<Self> {
        Self::find_and_load_in(Path::new("."), explicit_path)
    }

    fn find_and_load_in(dir: &Path, explicit_path: Option<&str>) -> Result<Self> {
        if let Some(path) = explicit_path {
            return Self::load_from_path(Path::new(path));
        }

        for c in Self::CANDIDATES {
            let p = dir.join(c);
            if p.exists() {
                if *c == ".coderabbit.yaml" {
                    info!("Detected legacy .coderabbit.yaml. Parsing with backward compatibility.");
                    return Self::load_legacy_coderabbit(&p);
                }
                info!("Loading config from {}", c);
                return Self::load_from_path(&p);
            }
        }

        debug!("No configuration file found. Using built-in defaults.");
        Ok(Self::default())
    }

    /// Validates configuration invariants across file-loaded and programmatically constructed configs.
    pub fn validate(&self) -> Result<()> {
        if self.review.max_diff_tokens < 10 {
            anyhow::bail!("review.max_diff_tokens must be at least 10 tokens");
        }
        Ok(())
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        Self::load_from_path_with_env(path, |key| std::env::var(key).ok())
    }

    fn load_from_path_with_env(path: &Path, env: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read config from {:?}", path))?;

        let mut cfg: RevueConfig = serde_saphyr::from_str(&content)
            .with_context(|| format!("Failed to parse YAML from {:?}", path))?;

        if cfg.forge.url.trim().is_empty()
            && let Some(url) = env("FORGEJO_URL")
        {
            cfg.forge.url = url;
        }

        if cfg.forge.github_token.is_none() {
            cfg.forge.github_token = env("GITHUB_TOKEN");
        }

        if cfg.forge.forgejo_token.is_none() {
            cfg.forge.forgejo_token = env("FORGEJO_TOKEN");
        }

        if cfg.forge.webhook_secret.is_none() {
            cfg.forge.webhook_secret = env("REVUE_WEBHOOK_SECRET");
        }

        if cfg.server.api_key.is_none() {
            cfg.server.api_key = env("REVUE_API_KEY");
        }

        cfg.validate()?;

        Ok(cfg)
    }

    /// Convert legacy .coderabbit.yaml into native RevueConfig
    fn load_legacy_coderabbit(path: &Path) -> Result<Self> {
        #[derive(Deserialize)]
        struct LegacyConfig {
            language: Option<String>,
            tone_instructions: Option<String>,
            reviews: Option<LegacyReviews>,
        }

        #[derive(Deserialize)]
        struct LegacyReviews {
            high_level_summary: Option<bool>,
            path_filters: Option<Vec<String>>,
            path_instructions: Option<Vec<LegacyPathInstruction>>,
        }

        #[derive(Deserialize)]
        struct LegacyPathInstruction {
            path: String,
            instructions: String,
        }

        let content = std::fs::read_to_string(path)?;
        let legacy: LegacyConfig = serde_saphyr::from_str(&content)?;

        let mut config = Self::default();

        if let Some(lang) = legacy.language {
            config.review.language = lang;
        }
        if let Some(tone) = legacy.tone_instructions {
            config.review.tone = tone;
        }
        if let Some(reviews) = legacy.reviews {
            if let Some(summary) = reviews.high_level_summary {
                config.review.summary = summary;
            }
            if let Some(filters) = reviews.path_filters {
                for filter in filters {
                    if let Some(negated) = filter.strip_prefix('!') {
                        let trimmed = negated.trim();
                        if !trimmed.is_empty() && !config.review.ignore.iter().any(|i| i == trimmed)
                        {
                            config.review.ignore.push(trimmed.to_string());
                        }
                    }
                }
            }
            if let Some(instructions) = reviews.path_instructions {
                config.review.rules = instructions
                    .into_iter()
                    .map(|i| PathRule {
                        path: i.path,
                        instructions: i.instructions,
                    })
                    .collect();
            }
        }

        Ok(config)
    }

    /// Generate sample .revue.yaml content
    pub fn default_yaml_template() -> &'static str {
        r#"# revue configuration
version: 1

# Forge configuration
forge:
  # "forgejo", "gitea", "github", or "auto" (detected from git remote / forge.url)
  type: auto
  # Base URL when using a self-hosted Forgejo or Gitea instance (or set FORGEJO_URL)
  # url: "https://git.example.com"
  # Webhook HMAC secret for signature verification (or set REVUE_WEBHOOK_SECRET)
  # webhook_secret: "your-shared-secret"

# Multi-model provider cascade (primary -> fallback 1 -> fallback 2)
providers:
  cascade:
    - antigravity  # Google Gemini subscription via Antigravity CLI ($0 key, zero setup)
    - mesh-llm     # Fleet P2P GPU mesh (via local router or orin-nano)
    - gemini-api   # Google AI Studio REST API (fallback if key is set)
    - ollama       # Local offline GPU inference (fallback)
    - claude       # Claude Code CLI (last resort)

  mesh_llm_url: "http://127.0.0.1:9337/v1"
  mesh_llm_model: "Qwen3-4B-Q4_K_M"
  ollama_url: "http://127.0.0.1:11434"
  ollama_model: "qwen2.5-coder:14b"
  gemini_model: "gemini-2.0-flash"

# Review settings and inspection rules
review:
  language: en-GB
  tone: "Short and direct. Lead with the problem and the fix. No praise, no filler."
  
  # Two-pass verification: Pass 1 discovers candidate bugs, Pass 2 judges & filters false positives
  two_pass: true

  # Pass 0: Deterministic static AST analysis via Semgrep before LLM cascade
  semgrep: true
  # Optional explicit config path (defaults to .semgrep/ or .semgrep.yml in repo root)
  # semgrep_config: ".semgrep"

  # Minimum severity level to post inline comments: info | warning | error | critical
  min_severity: warning

  # Glob patterns to ignore
  ignore:
    - "**/flake.lock"
    - "**/Cargo.lock"
    - "**/package-lock.json"
    - "dist/**"
    - "target/**"

  # Agent skills (SKILL.md directories) to add to the prompt when a changed file
  # matches. Only skills listed here are used.
  # skills_dir: "/etc/revue/skills"
  # skills:
  #   - name: svelte-core-bestpractices
  #     paths: ["**/*.svelte"]
  # Upper bound for all skill text in one prompt
  # max_skills_chars: 16000

  # Path-specific rules and domain instructions
  rules:
    - path: "**"
      instructions: |
        Every workaround or fix for someone else's bug needs an upstream issue link.
        Flag workarounds without one.

    - path: "**/*.nix"
      instructions: |
        No plaintext secrets: anything in the Nix store is world-readable.

    - path: "**/*.rs"
      instructions: |
        Check for unwrap() in production paths, missing error propagation,
        and potential deadlocks.

    - path: "**/*.sh"
      instructions: |
        Scripts run under `set -euo pipefail`: flag unbound variables and unquoted expansions.
"#
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_native_revue_yaml() {
        let yaml = RevueConfig::default_yaml_template();
        let config: RevueConfig =
            serde_saphyr::from_str(yaml).expect("Template should be valid YAML");
        assert_eq!(config.version, 1);
        assert_eq!(config.forge.url, default_forge_url());
        assert_eq!(config.providers.cascade.len(), 5);
        assert_eq!(config.providers.cascade[0], "antigravity");
        assert_eq!(config.providers.cascade[1], "mesh-llm");
        assert!(config.review.semgrep);
        assert!(config.review.ignore.contains(&"**/flake.lock".to_string()));
    }

    #[test]
    fn test_skill_rules_parse_and_default_to_none() {
        let cfg: RevueConfig = serde_saphyr::from_str(
            "review:\n  max_skills_chars: 500\n  skills:\n    - name: nix-style\n      paths: [\"**/*.nix\"]\n",
        )
        .unwrap();
        let rules = cfg.review.skills;
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name, "nix-style");
        assert_eq!(rules[0].paths, vec!["**/*.nix".to_string()]);
        assert_eq!(cfg.review.max_skills_chars, 500);

        let unset: RevueConfig = serde_saphyr::from_str("version: 1\n").unwrap();
        assert!(unset.review.skills.is_empty());
        assert_eq!(unset.review.max_skills_chars, 16_000);
    }

    #[test]
    fn test_partial_review_section_keeps_lockfiles_ignored() {
        let partial: RevueConfig =
            serde_saphyr::from_str("review:\n  min_severity: error\n").unwrap();
        assert_eq!(partial.review.ignore, ReviewSection::default().ignore);
        assert!(partial.review.ignore.contains(&"**/flake.lock".to_string()));

        let explicit: RevueConfig = serde_saphyr::from_str("review:\n  ignore: []\n").unwrap();
        assert!(explicit.review.ignore.is_empty());
    }

    #[test]
    fn test_legacy_coderabbit_conversion() {
        let legacy_yaml = r#"
language: en-GB
tone_instructions: "Direct and crisp"
reviews:
  high_level_summary: true
  path_filters:
    - "!**/vendor/**"
    - "src/**/*.rs"
  path_instructions:
    - path: "**/*.nix"
      instructions: "No plaintext secrets"
"#;
        let tmp_path = std::env::temp_dir().join("test_coderabbit.yaml");
        std::fs::write(&tmp_path, legacy_yaml).unwrap();

        let config = RevueConfig::load_legacy_coderabbit(&tmp_path)
            .expect("Legacy conversion should succeed");
        let _ = std::fs::remove_file(tmp_path);
        assert_eq!(config.review.language, "en-GB");
        assert_eq!(config.review.tone, "Direct and crisp");
        // Preserves default ignores and appends negated filter, ignoring positive include filter
        assert!(
            config
                .review
                .ignore
                .contains(&"**/package-lock.json".to_string())
        );
        assert!(config.review.ignore.contains(&"**/vendor/**".to_string()));
        assert!(!config.review.ignore.contains(&"src/**/*.rs".to_string()));
        assert_eq!(config.review.rules.len(), 1);
        assert_eq!(config.review.rules[0].instructions, "No plaintext secrets");
    }

    #[test]
    fn test_malformed_yaml_and_missing_explicit_path_fail_cleanly() {
        let bad_dir = std::env::temp_dir().join(format!("revue-bad-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&bad_dir).unwrap();
        let bad_file = bad_dir.join("broken.yaml");
        std::fs::write(&bad_file, "version: [unclosed\n  review: : :\n").unwrap();

        assert!(RevueConfig::find_and_load(Some(bad_file.to_str().unwrap())).is_err());
        assert!(RevueConfig::find_and_load(Some("/nonexistent/revue-missing.yaml")).is_err());

        let minimal_file = bad_dir.join("minimal.yaml");
        std::fs::write(&minimal_file, "review:\n  min_severity: error\n").unwrap();
        let cfg = RevueConfig::find_and_load(Some(minimal_file.to_str().unwrap())).unwrap();
        assert_eq!(cfg.review.min_severity, "error");
        assert!(cfg.review.two_pass);

        let _ = std::fs::remove_dir_all(bad_dir);
    }

    struct TempTestDir(std::path::PathBuf);

    impl TempTestDir {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "revue-cfg-test-{label}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn validate_enforces_max_diff_tokens_lower_bound() {
        for invalid in [0, 1, 9] {
            let mut cfg = RevueConfig::default();
            cfg.review.max_diff_tokens = invalid;
            let err = cfg
                .validate()
                .expect_err(&format!("max_diff_tokens={invalid} should fail"));
            assert!(
                err.to_string().contains("at least 10"),
                "unexpected error for {invalid}: {err}"
            );
        }

        for valid in [10, 11, 24_000] {
            let mut cfg = RevueConfig::default();
            cfg.review.max_diff_tokens = valid;
            cfg.validate()
                .unwrap_or_else(|e| panic!("max_diff_tokens={valid} should pass: {e}"));
        }

        let dir = TempTestDir::new("validate-yaml");
        let too_small = dir.path().join("too-small.yaml");
        std::fs::write(&too_small, "review:\n  max_diff_tokens: 9\n").unwrap();
        assert!(RevueConfig::load_from_path(&too_small).is_err());

        let exact_min = dir.path().join("exact-min.yaml");
        std::fs::write(&exact_min, "review:\n  max_diff_tokens: 10\n").unwrap();
        let cfg = RevueConfig::load_from_path(&exact_min).unwrap();
        assert_eq!(cfg.review.max_diff_tokens, 10);
    }

    #[test]
    fn load_from_path_prefers_file_values_over_env_fallbacks() {
        let dir = TempTestDir::new("env-file-wins");
        let cfg_file = dir.path().join(".revue.yaml");
        std::fs::write(
            &cfg_file,
            r#"
forge:
  type: forgejo
  url: "https://git.file.example"
  github_token: "file-gh-token"
  forgejo_token: "file-fj-token"
  webhook_secret: "file-webhook-secret"
server:
  api_key: "file-api-key"
"#,
        )
        .unwrap();

        let cfg = RevueConfig::load_from_path_with_env(&cfg_file, |key| match key {
            "FORGEJO_URL" => Some("https://git.env.example".to_string()),
            "GITHUB_TOKEN" => Some("env-gh-token".to_string()),
            "FORGEJO_TOKEN" => Some("env-fj-token".to_string()),
            "REVUE_WEBHOOK_SECRET" => Some("env-webhook-secret".to_string()),
            "REVUE_API_KEY" => Some("env-api-key".to_string()),
            _ => None,
        })
        .unwrap();

        assert_eq!(cfg.forge.url, "https://git.file.example");
        assert_eq!(cfg.forge.github_token.as_deref(), Some("file-gh-token"));
        assert_eq!(cfg.forge.forgejo_token.as_deref(), Some("file-fj-token"));
        assert_eq!(
            cfg.forge.webhook_secret.as_deref(),
            Some("file-webhook-secret")
        );
        assert_eq!(cfg.server.api_key.as_deref(), Some("file-api-key"));
    }

    #[test]
    fn load_from_path_falls_back_to_env_when_file_values_omitted_or_blank() {
        let dir = TempTestDir::new("env-fallback");
        let cfg_file = dir.path().join(".revue.yaml");
        std::fs::write(
            &cfg_file,
            r#"
forge:
  type: forgejo
  url: "   "
server:
  bind: "127.0.0.1:8383"
"#,
        )
        .unwrap();

        let cfg = RevueConfig::load_from_path_with_env(&cfg_file, |key| match key {
            "FORGEJO_URL" => Some("https://git.env.example".to_string()),
            "GITHUB_TOKEN" => Some("env-gh-token".to_string()),
            "FORGEJO_TOKEN" => Some("env-fj-token".to_string()),
            "REVUE_WEBHOOK_SECRET" => Some("env-webhook-secret".to_string()),
            "REVUE_API_KEY" => Some("env-api-key".to_string()),
            _ => None,
        })
        .unwrap();

        assert_eq!(cfg.forge.url, "https://git.env.example");
        assert_eq!(cfg.forge.github_token.as_deref(), Some("env-gh-token"));
        assert_eq!(cfg.forge.forgejo_token.as_deref(), Some("env-fj-token"));
        assert_eq!(
            cfg.forge.webhook_secret.as_deref(),
            Some("env-webhook-secret")
        );
        assert_eq!(cfg.server.api_key.as_deref(), Some("env-api-key"));

        let unset = RevueConfig::load_from_path_with_env(&cfg_file, |_| None).unwrap();
        assert_eq!(unset.forge.url, "   ");
        assert_eq!(unset.forge.github_token, None);
        assert_eq!(unset.forge.forgejo_token, None);
        assert_eq!(unset.forge.webhook_secret, None);
        assert_eq!(unset.server.api_key, None);
    }

    #[test]
    fn find_and_load_in_respects_candidate_precedence() {
        // 1. Empty directory falls back to built-in defaults.
        let empty = TempTestDir::new("cand-empty");
        let default_cfg = RevueConfig::find_and_load_in(empty.path(), None).unwrap();
        assert_eq!(default_cfg.review.language, "en-GB");
        assert_eq!(default_cfg.review.min_severity, "warning");

        // 2. Legacy .coderabbit.yaml loads when no native file is present.
        let legacy_only = TempTestDir::new("cand-legacy");
        std::fs::write(
            legacy_only.path().join(".coderabbit.yaml"),
            "language: de-DE\ntone_instructions: \"Legacy tone\"\n",
        )
        .unwrap();
        let legacy_cfg = RevueConfig::find_and_load_in(legacy_only.path(), None).unwrap();
        assert_eq!(legacy_cfg.review.language, "de-DE");
        assert_eq!(legacy_cfg.review.tone, "Legacy tone");

        // 3. .revue.yaml takes precedence over revue.yaml and .coderabbit.yaml.
        let precedence = TempTestDir::new("cand-precedence");
        std::fs::write(
            precedence.path().join(".coderabbit.yaml"),
            "language: de-DE\n",
        )
        .unwrap();
        std::fs::write(
            precedence.path().join("revue.yaml"),
            "review:\n  language: fr-FR\n",
        )
        .unwrap();
        let from_revue_yaml = RevueConfig::find_and_load_in(precedence.path(), None).unwrap();
        assert_eq!(from_revue_yaml.review.language, "fr-FR");

        std::fs::write(
            precedence.path().join(".revue.yaml"),
            "review:\n  language: en-US\n",
        )
        .unwrap();
        let from_dot_revue = RevueConfig::find_and_load_in(precedence.path(), None).unwrap();
        assert_eq!(from_dot_revue.review.language, "en-US");
    }
}
