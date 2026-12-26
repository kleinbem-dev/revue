//! Pass 0 deterministic AST scanning via Semgrep.

use crate::config::RevueConfig;
use crate::diff::ParsedDiff;
use crate::reviewer::{ReviewIssue, ReviewOutput};
use serde::Deserialize;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Deserialize)]
pub struct SemgrepOutput {
    #[serde(default)]
    pub results: Vec<SemgrepResult>,
    #[serde(default)]
    pub errors: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct SemgrepResult {
    pub check_id: String,
    pub path: String,
    pub start: SemgrepPosition,
    #[serde(default)]
    pub end: Option<SemgrepPosition>,
    pub extra: SemgrepExtra,
}

#[derive(Debug, Deserialize)]
pub struct SemgrepPosition {
    pub line: u64,
    #[serde(default)]
    pub col: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct SemgrepExtra {
    pub message: String,
    #[serde(default)]
    pub severity: String,
    #[serde(default)]
    pub lines: Option<String>,
    #[serde(default)]
    pub fix: Option<String>,
}

/// Parses raw Semgrep JSON output into scrubbed [`ReviewIssue`] values.
pub fn parse_semgrep_results(raw_json: &str) -> Vec<ReviewIssue> {
    parse_semgrep_findings_with_spans(raw_json)
        .into_iter()
        .map(|(issue, _)| issue)
        .collect()
}

fn parse_semgrep_findings_with_spans(raw_json: &str) -> Vec<(ReviewIssue, Option<u64>)> {
    let output = match serde_json::from_str::<SemgrepOutput>(raw_json) {
        Ok(out) => out,
        Err(e) => {
            tracing::warn!("Failed to deserialize Semgrep JSON output: {}", e);
            return Vec::new();
        }
    };

    if !output.errors.is_empty() {
        tracing::warn!(
            "Semgrep reported {} internal error(s) during scan: {:?}",
            output.errors.len(),
            output.errors
        );
    }

    output
        .results
        .into_iter()
        .map(|res| {
            let severity = match res.extra.severity.to_uppercase().as_str() {
                "ERROR" => {
                    let id_lower = res.check_id.to_lowercase();
                    if id_lower.contains("sec")
                        || id_lower.contains("vuln")
                        || id_lower.contains("cve")
                    {
                        "security".to_string()
                    } else {
                        "bug".to_string()
                    }
                }
                "WARNING" => "warning".to_string(),
                _ => "warning".to_string(),
            };

            let clean_path = res.path.strip_prefix("./").unwrap_or(&res.path).to_string();
            let title = format!("AST Rule: {}", res.check_id);
            let end_line = res.end.map(|e| e.line);
            (
                ReviewIssue {
                    file: clean_path,
                    line: res.start.line,
                    severity,
                    title,
                    comment: crate::scrubber::scrub_diff(&res.extra.message).0,
                    suggestion: res.extra.fix.map(|fix| crate::scrubber::scrub_diff(&fix).0),
                    confidence: Some(10),
                },
                end_line,
            )
        })
        .collect()
}

/// Runs Semgrep against modified files using only trusted rules outside the PR checkout.
pub async fn run_semgrep_pass0(
    diff: &ParsedDiff,
    config: &RevueConfig,
    scan_root: Option<&Path>,
    trusted_rules_root: Option<&Path>,
) -> Vec<ReviewIssue> {
    if !config.review.semgrep || diff.files.is_empty() {
        return Vec::new();
    }

    let Some(root) = scan_root else {
        tracing::debug!("No local checkout path provided for Semgrep Pass 0; skipping");
        return Vec::new();
    };

    let canonical_root = root.canonicalize().ok();
    let valid_targets: Vec<String> = diff
        .files
        .iter()
        .map(|f| f.new_path.clone())
        .filter(|p| {
            let full_path = root.join(p);
            if !full_path.is_file() {
                return false;
            }
            if let Some(ref canon_root) = canonical_root {
                if let Ok(canon_file) = full_path.canonicalize() {
                    return canon_file.starts_with(canon_root);
                }
                return false;
            }
            true
        })
        .collect();

    if valid_targets.is_empty() {
        tracing::debug!("No modified files found on disk for Semgrep Pass 0; skipping");
        return Vec::new();
    }

    // Resolve trusted Semgrep configuration from daemon settings or canonical host checkout,
    // NEVER from the untrusted PR checkout root.
    let config_arg = if let Some(cfg) = &config.review.semgrep_config {
        let p = Path::new(cfg);
        if let Ok(canon) = p.canonicalize() {
            Some(canon.to_string_lossy().to_string())
        } else if cfg.starts_with("p/")
            || cfg.starts_with("r/")
            || cfg.starts_with("s/")
            || cfg.starts_with("http://")
            || cfg.starts_with("https://")
        {
            Some(cfg.clone())
        } else if cfg == "auto" {
            // Note: Semgrep CLI rejects '--config auto' when '--metrics=off' is passed.
            // Upstream: semgrep/semgrep#11649 (open)
            tracing::warn!(
                "Semgrep '--config auto' requires metrics; with '--metrics=off' this fails before scanning. Specify an explicit ruleset like 'p/default'."
            );
            Some(cfg.clone())
        } else {
            tracing::warn!("Rejecting unresolvable local Semgrep config path: {}", cfg);
            return Vec::new();
        }
    } else if let Some(trusted) = trusted_rules_root {
        if trusted.join(".semgrep").exists() {
            trusted
                .join(".semgrep")
                .canonicalize()
                .ok()
                .map(|p| p.to_string_lossy().to_string())
        } else if trusted.join(".semgrep.yml").exists() {
            trusted
                .join(".semgrep.yml")
                .canonicalize()
                .ok()
                .map(|p| p.to_string_lossy().to_string())
        } else if trusted.join(".semgrep.yaml").exists() {
            trusted
                .join(".semgrep.yaml")
                .canonicalize()
                .ok()
                .map(|p| p.to_string_lossy().to_string())
        } else {
            None
        }
    } else {
        None
    };

    // When scanning an untrusted PR checkout distinct from the trusted rules checkout,
    // ensure resolved config does not reside within the scan root.
    if let (Some(scan), Some(cfg_str)) = (scan_root, &config_arg) {
        let is_distinct_checkout = match trusted_rules_root {
            Some(trusted) => match (scan.canonicalize(), trusted.canonicalize()) {
                (Ok(s), Ok(t)) => s != t,
                _ => true,
            },
            None => true,
        };
        if is_distinct_checkout && let Ok(scan_canon) = scan.canonicalize() {
            let cfg_path = Path::new(cfg_str);
            if let Ok(cfg_canon) = cfg_path.canonicalize()
                && cfg_canon.starts_with(&scan_canon)
            {
                tracing::warn!(
                    "Rejecting Semgrep config resolving inside PR checkout: {:?}",
                    cfg_canon
                );
                return Vec::new();
            }
        }
    }

    let Some(config_arg) = config_arg else {
        tracing::debug!(
            "No trusted Semgrep rules configuration (.semgrep/ or .semgrep.yml) found; skipping Pass 0"
        );
        return Vec::new();
    };

    let semgrep_bin = std::env::var("SEMGREP_BIN").unwrap_or_else(|_| "semgrep".to_string());

    let mut cmd = tokio::process::Command::new(&semgrep_bin);
    cmd.arg("scan")
        .arg("--quiet")
        .arg("--json")
        .arg("--disable-version-check")
        .arg("--metrics=off")
        .arg("--config")
        .arg(config_arg)
        .arg("--");

    for target in &valid_targets {
        cmd.arg(target);
    }

    cmd.current_dir(root).kill_on_drop(true);
    if let Err(e) = crate::sandbox::confine(&mut cmd, crate::sandbox::Tool::Semgrep) {
        tracing::warn!("Skipping Semgrep Pass 0: {}", e);
        return Vec::new();
    }

    let output = match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                // Every review hits this on a host without semgrep: warn once per process.
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    tracing::warn!(
                        "semgrep binary '{}' not found in PATH; skipping Pass 0 AST scans (install semgrep or set review.semgrep: false)",
                        semgrep_bin
                    );
                });
            } else {
                tracing::warn!("Failed to execute semgrep for Pass 0: {}", e);
            }
            return Vec::new();
        }
        Err(_) => {
            tracing::warn!("Semgrep Pass 0 subprocess timed out after 30 seconds; skipping");
            return Vec::new();
        }
    };

    if !output.status.success() {
        let stderr_str = String::from_utf8_lossy(&output.stderr);
        tracing::warn!(
            "Semgrep Pass 0 exited with status {}; deterministic findings may be missing: {}",
            output.status,
            stderr_str.trim()
        );
    }

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let all_findings = parse_semgrep_findings_with_spans(&stdout_str);

    let relevant_findings: Vec<ReviewIssue> = all_findings
        .into_iter()
        .filter_map(|(mut issue, end_line)| {
            if diff.is_added_line(&issue.file, issue.line) {
                Some(issue)
            } else if let Some(end) = end_line {
                if let Some(added) =
                    diff.find_first_added_line_in_range(&issue.file, issue.line, end)
                {
                    issue.line = added;
                    Some(issue)
                } else {
                    None
                }
            } else {
                None
            }
        })
        .collect();

    if !relevant_findings.is_empty() {
        tracing::info!(
            "Semgrep Pass 0 discovered {} deterministic AST rule violation(s) in diff",
            relevant_findings.len()
        );
    }

    relevant_findings
}

/// Merges deterministic Pass 0 AST findings into the review output without duplicates.
pub fn merge_pass0_findings(review: &mut ReviewOutput, pass0_issues: Vec<ReviewIssue>) {
    if pass0_issues.is_empty() {
        return;
    }
    for issue in pass0_issues {
        let exists = review.issues.iter().any(|existing| {
            existing.file == issue.file
                && existing.line == issue.line
                && (existing.title == issue.title
                    || existing.comment.trim() == issue.comment.trim())
        });
        if !exists {
            review.issues.push(issue);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_semgrep_json_results() {
        let sample = r#"{
            "errors": [],
            "results": [
                {
                    "check_id": "rules.security.no-hardcoded-keys",
                    "path": "./hosts/nixos-nvme/default.nix",
                    "start": { "line": 42, "col": 5 },
                    "extra": {
                        "message": "Do not hardcode private keys in repository files",
                        "severity": "ERROR",
                        "lines": "key = \"xyz\";",
                        "fix": "sops.secrets.key = { ... };"
                    }
                },
                {
                    "check_id": "rules.no-options-in-hosts",
                    "path": "hosts/nixos-nvme/default.nix",
                    "start": { "line": 15, "col": 1 },
                    "extra": {
                        "message": "Declare options in modules, not host definitions",
                        "severity": "WARNING",
                        "lines": "options = { ... };"
                    }
                }
            ]
        }"#;

        let issues = parse_semgrep_results(sample);
        assert_eq!(issues.len(), 2);

        assert_eq!(issues[0].file, "hosts/nixos-nvme/default.nix");
        assert_eq!(issues[0].line, 42);
        assert_eq!(issues[0].severity, "security");
        assert_eq!(
            issues[0].title,
            "AST Rule: rules.security.no-hardcoded-keys"
        );
        assert_eq!(
            issues[0].comment,
            "Do not hardcode private keys in repository files"
        );
        assert_eq!(
            issues[0].suggestion.as_deref(),
            Some("sops.secrets.key = { ... };")
        );

        assert_eq!(issues[1].file, "hosts/nixos-nvme/default.nix");
        assert_eq!(issues[1].line, 15);
        assert_eq!(issues[1].severity, "warning");
        assert_eq!(issues[1].suggestion, None);
    }

    #[test]
    fn test_merge_pass0_findings() {
        let mut review = ReviewOutput {
            summary: "Initial".to_string(),
            issues: vec![ReviewIssue {
                file: "src/main.rs".to_string(),
                line: 2,
                severity: "bug".to_string(),
                title: "Semgrep Bug".to_string(),
                comment: "Exact duplicate finding".to_string(),
                suggestion: None,
                confidence: Some(10),
            }],
        };

        let pass0_issues = vec![
            ReviewIssue {
                file: "src/main.rs".to_string(),
                line: 2,
                severity: "bug".to_string(),
                title: "Semgrep Bug".to_string(),
                comment: "Exact duplicate finding".to_string(),
                suggestion: None,
                confidence: Some(10),
            },
            ReviewIssue {
                file: "src/main.rs".to_string(),
                line: 2,
                severity: "security".to_string(),
                title: "Distinct Sec Bug".to_string(),
                comment: "Separate vulnerability on line 2".to_string(),
                suggestion: None,
                confidence: Some(10),
            },
            ReviewIssue {
                file: "src/lib.rs".to_string(),
                line: 10,
                severity: "security".to_string(),
                title: "Semgrep Sec".to_string(),
                comment: "New issue".to_string(),
                suggestion: None,
                confidence: Some(10),
            },
        ];

        merge_pass0_findings(&mut review, pass0_issues);
        assert_eq!(review.issues.len(), 3);
        assert_eq!(review.issues[0].title, "Semgrep Bug");
        assert_eq!(review.issues[1].title, "Distinct Sec Bug");
        assert_eq!(review.issues[2].title, "Semgrep Sec");
    }
}
