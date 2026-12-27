use super::FilePatch;
use anyhow::{Result, anyhow};

/// Parses `@@ -old_start[,old_count] +new_start[,new_count] @@ [heading]`.
pub(super) fn parse_hunk_header(line: &str) -> Result<(u64, u64, u64, u64)> {
    let inner = line
        .strip_prefix("@@")
        .and_then(|s| s.split("@@").next())
        .map(str::trim)
        .ok_or_else(|| anyhow!("Malformed hunk header: `{line}`"))?;

    let mut parts = inner.split_whitespace();
    let old_spec = parts
        .next()
        .and_then(|s| s.strip_prefix('-'))
        .ok_or_else(|| anyhow!("Malformed old range in hunk header: `{line}`"))?;
    let new_spec = parts
        .next()
        .and_then(|s| s.strip_prefix('+'))
        .ok_or_else(|| anyhow!("Malformed new range in hunk header: `{line}`"))?;

    let (old_start, old_count) = parse_hunk_range(old_spec)
        .ok_or_else(|| anyhow!("Invalid old line numbers in hunk header: `{line}`"))?;
    let (new_start, new_count) = parse_hunk_range(new_spec)
        .ok_or_else(|| anyhow!("Invalid new line numbers in hunk header: `{line}`"))?;

    Ok((old_start, old_count, new_start, new_count))
}

fn parse_hunk_range(spec: &str) -> Option<(u64, u64)> {
    if let Some((start_s, count_s)) = spec.split_once(',') {
        Some((start_s.parse().ok()?, count_s.parse().ok()?))
    } else {
        Some((spec.parse().ok()?, 1))
    }
}

pub(super) fn parse_header_path(raw: &str) -> String {
    let before_tab = raw.split('\t').next().unwrap_or(raw);
    let trimmed_start = before_tab.trim_start();
    if let Some(rest) = trimmed_start.strip_prefix('"') {
        return unescape_git_quoted_path(rest);
    }
    trimmed_start.to_string()
}

/// Decodes a Git C-quoted pathname (after the opening `"`) in a single pass, including octal UTF-8 bytes.
fn unescape_git_quoted_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'"' => break,
            b'\\' if i + 1 < bytes.len() => {
                i += 1;
                match bytes[i] {
                    b'0'..=b'7' => {
                        let mut val = (bytes[i] - b'0') as u32;
                        for _ in 0..2 {
                            if i + 1 < bytes.len() && matches!(bytes[i + 1], b'0'..=b'7') {
                                i += 1;
                                val = val * 8 + (bytes[i] - b'0') as u32;
                            } else {
                                break;
                            }
                        }
                        out.push((val & 0xff) as u8);
                    }
                    b'a' => out.push(0x07),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'v' => out.push(0x0b),
                    b'\\' => out.push(b'\\'),
                    b'"' => out.push(b'"'),
                    other => out.push(other),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }

    String::from_utf8_lossy(&out).into_owned()
}

/// Statistics summarizing token budgeting and file compression for review payloads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffBudgetStats {
    pub total_files: usize,
    pub included_files: usize,
    pub omitted_ignored_files: usize,
    pub omitted_generated_files: usize,
    pub omitted_budget_files: usize,
    pub estimated_tokens: usize,
}

/// Heuristic check for auto-generated lockfiles, build artifacts, or minified assets.
pub fn is_likely_generated_or_lockfile(path: &str) -> bool {
    let lower = path.to_lowercase();
    let basename = lower.rsplit('/').next().unwrap_or(&lower);

    if matches!(
        basename,
        "cargo.lock"
            | "flake.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lockb"
            | "composer.lock"
            | "poetry.lock"
            | "pipfile.lock"
            | "go.sum"
            | "gemfile.lock"
    ) {
        return true;
    }

    if basename.ends_with(".min.js")
        || basename.ends_with(".min.css")
        || basename.ends_with(".map")
        || basename.ends_with(".bundle.js")
    {
        return true;
    }

    path.starts_with("vendor/")
        || path.contains("/vendor/")
        || path.starts_with("node_modules/")
        || path.contains("/node_modules/")
}

/// Semantic review priority: 1 = core logic/source, 2 = tests & configuration, 3 = documentation & assets.
pub fn classify_file_priority(path: &str) -> u8 {
    let lower = path.to_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);

    let in_test_dir = lower
        .split('/')
        .any(|seg| matches!(seg, "test" | "tests" | "spec" | "specs" | "__tests__"));
    if in_test_dir
        || file_name.starts_with("test_")
        || file_name.contains(".test.")
        || file_name.contains(".spec.")
        || file_name.contains("_test.")
        || file_name.contains("_spec.")
    {
        return 2;
    }

    if matches!(
        ext,
        "toml" | "yaml" | "yml" | "json" | "env" | "ini" | "cfg"
    ) {
        return 2;
    }

    if matches!(
        ext,
        "md" | "txt" | "rst" | "html" | "svg" | "png" | "jpg" | "jpeg" | "ico"
    ) {
        return 3;
    }

    if matches!(
        ext,
        "rs" | "go"
            | "py"
            | "ts"
            | "js"
            | "svelte"
            | "c"
            | "cpp"
            | "h"
            | "hpp"
            | "zig"
            | "nix"
            | "sh"
            | "bash"
            | "sql"
            | "java"
            | "kt"
            | "swift"
            | "rb"
            | "php"
            | "cs"
    ) {
        return 1;
    }

    2
}

pub(super) fn count_patch_lines(f: &FilePatch) -> (usize, usize) {
    let mut added = 0;
    let mut removed = 0;
    for h in &f.hunks {
        for l in &h.lines {
            if l.starts_with('+') {
                added += 1;
            } else if l.starts_with('-') {
                removed += 1;
            }
        }
    }
    (added, removed)
}

pub(super) fn effective_path(f: &FilePatch) -> &str {
    if f.new_path == "/dev/null" {
        f.old_path.as_deref().unwrap_or(&f.new_path)
    } else {
        &f.new_path
    }
}

pub(super) fn clean_diff_path(path: &str) -> String {
    path.strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path)
        .to_string()
}

pub(super) fn clean_glob(pattern: &str) -> String {
    pattern.trim_start_matches('/').to_string()
}

pub(super) fn sanitize_header_path(path: &str) -> String {
    path.replace(['\r', '\n'], " ")
}

