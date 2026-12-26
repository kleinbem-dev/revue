use regex::{Captures, Regex};
use std::sync::LazyLock;
use tracing::info;

enum RuleReplacement {
    Marker(&'static str),
    PrivateKey,
    UriPassword,
    AwsSecret,
    CredentialAssignment,
}

static RULES: LazyLock<Vec<(Regex, RuleReplacement)>> = LazyLock::new(|| {
    vec![
        (
            Regex::new(
                r"(?s)-----BEGIN (?:[A-Z0-9 ]+ )?PRIVATE KEY-----.*?-----END (?:[A-Z0-9 ]+ )?PRIVATE KEY-----",
            )
            .unwrap(),
            RuleReplacement::PrivateKey,
        ),
        (
            Regex::new(
                r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9_]{36,255}\b|\bgithub_pat_[A-Za-z0-9_]{82}\b",
            )
            .unwrap(),
            RuleReplacement::Marker("[REDACTED_SECRET:GITHUB_TOKEN]"),
        ),
        (
            Regex::new(r"\bglpat-[0-9a-zA-Z_\-]{20,}\b").unwrap(),
            RuleReplacement::Marker("[REDACTED_SECRET:GITLAB_TOKEN]"),
        ),
        (
            Regex::new(r"\bAKIA[0-9A-Z]{16}\b").unwrap(),
            RuleReplacement::Marker("[REDACTED_SECRET:AWS_ACCESS_KEY]"),
        ),
        (
            Regex::new(
                r#"(?i)(?:"(?:aws_secret_access_key|aws_secret_key)"|'(?:aws_secret_access_key|aws_secret_key)'|\b(?:aws_secret_access_key|aws_secret_key)\b)\s*[:=]\s*["']?([A-Za-z0-9/+=]{40})["']?"#,
            )
            .unwrap(),
            RuleReplacement::AwsSecret,
        ),
        (
            Regex::new(r"\bAIza[0-9A-Za-z\-_]{35}").unwrap(),
            RuleReplacement::Marker("[REDACTED_SECRET:GOOGLE_API_KEY]"),
        ),
        (
            Regex::new(r"\bsk-ant-[a-zA-Z0-9_\-]{32,}\b").unwrap(),
            RuleReplacement::Marker("[REDACTED_SECRET:ANTHROPIC_KEY]"),
        ),
        (
            Regex::new(r"\bsk-(?:proj-|admin-)?[a-zA-Z0-9_\-]{20,}\b").unwrap(),
            RuleReplacement::Marker("[REDACTED_SECRET:OPENAI_KEY]"),
        ),
        (
            Regex::new(r"\bxox[baprs]-[0-9a-zA-Z\-]{10,128}\b").unwrap(),
            RuleReplacement::Marker("[REDACTED_SECRET:SLACK_TOKEN]"),
        ),
        (
            Regex::new(r"(?i)\bBearer\s+eyJ[A-Za-z0-9_\-]+\.eyJ[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]+")
                .unwrap(),
            RuleReplacement::Marker("Bearer [REDACTED_SECRET:JWT]"),
        ),
        (
            Regex::new(
                r#"(?i)([a-z]+://[^:\s/@"'`,{}\[\]<>]+:)([^\s/?#"'`,{}\[\]<>]+)(@[^@\s/?#"'`,{}\[\]<>]+)"#,
            )
            .unwrap(),
            RuleReplacement::UriPassword,
        ),
        (
            Regex::new(
                r#"(?i)(?:"((?:[A-Za-z0-9_]*_)?(?:password|secret_key|api_key|auth_token|client_secret|access_token|private_key|token))"|'((?:[A-Za-z0-9_]*_)?(?:password|secret_key|api_key|auth_token|client_secret|access_token|private_key|token))'|\b((?:[A-Za-z0-9_]*_)?(?:password|secret_key|api_key|auth_token|client_secret|access_token|private_key|token))\b)(\s*[:=]\s*)(?:"([^"\\]*(?:\\.[^"\\]*)*)"|'([^'\\]*(?:\\.[^'\\]*)*)'|([^"'\s\r\n;&|,)}\]]+))"#,
            )
            .unwrap(),
            RuleReplacement::CredentialAssignment,
        ),
    ]
});

fn is_short_non_secret_password_type_or_sentinel(val: &str, sep: &str) -> bool {
    if val.len() >= 8 {
        return false;
    }
    let lowered = val.to_ascii_lowercase();
    if matches!(
        lowered.as_str(),
        "" | "null" | "none" | "nil" | "true" | "false"
    ) {
        return true;
    }
    if sep.contains(':') {
        return val.starts_with('&')
            || matches!(
                lowered.as_str(),
                "string"
                    | "str"
                    | "number"
                    | "bool"
                    | "boolean"
                    | "char"
                    | "any"
                    | "unknown"
                    | "never"
                    | "void"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "usize"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "isize"
                    | "f32"
                    | "f64"
            );
    }
    false
}

fn redact_private_key_preserving_lines(matched: &str) -> String {
    let mut out = String::new();
    for (idx, line) in matched.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let has_cr = line.ends_with('\r');
        let clean = line.strip_suffix('\r').unwrap_or(line);
        if idx == 0 {
            out.push_str("[REDACTED_SECRET:PRIVATE_KEY]");
        } else if let Some(first) = clean.as_bytes().first().copied()
            && matches!(first, b'+' | b'-' | b' ')
        {
            out.push(first as char);
            out.push_str("[REDACTED_SECRET:PRIVATE_KEY]");
        } else {
            out.push_str("[REDACTED_SECRET:PRIVATE_KEY]");
        }
        if has_cr {
            out.push('\r');
        }
    }
    out
}

fn is_complete_marker(v: &str) -> bool {
    v.starts_with("[REDACTED_SECRET:")
        && v.ends_with(']')
        && v.len() > "[REDACTED_SECRET:]".len()
        && v["[REDACTED_SECRET:".len()..v.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b == b'_')
}

/// Redacts credentials, private keys, and tokens from text before dispatching to LLM providers.
/// Returns the sanitized string and the number of secrets redacted.
pub fn scrub_diff(diff: &str) -> (String, usize) {
    let mut sanitized = diff.to_string();
    let mut total_redacted = 0;

    for (re, kind) in RULES.iter() {
        let mut rule_hits = 0usize;
        let replaced = match kind {
            RuleReplacement::Marker(marker) => re.replace_all(&sanitized, |_: &Captures| {
                rule_hits += 1;
                *marker
            }),
            RuleReplacement::PrivateKey => re.replace_all(&sanitized, |caps: &Captures| {
                rule_hits += 1;
                redact_private_key_preserving_lines(&caps[0])
            }),
            RuleReplacement::UriPassword => re.replace_all(&sanitized, |caps: &Captures| {
                let secret = &caps[2];
                if is_complete_marker(secret) {
                    return caps[0].to_string();
                }
                rule_hits += 1;
                format!("{}[REDACTED_SECRET:URI_PASSWORD]{}", &caps[1], &caps[3])
            }),
            RuleReplacement::AwsSecret => re.replace_all(&sanitized, |caps: &Captures| {
                let secret = &caps[1];
                if is_complete_marker(secret) {
                    return caps[0].to_string();
                }
                rule_hits += 1;
                caps[0].replace(secret, "[REDACTED_SECRET:AWS_SECRET_KEY]")
            }),
            RuleReplacement::CredentialAssignment => {
                re.replace_all(&sanitized, |caps: &Captures| {
                    let Some(full_match) = caps.get(0) else {
                        return String::new();
                    };
                    let full = full_match.as_str();
                    let raw_key = caps
                        .get(1)
                        .or_else(|| caps.get(2))
                        .or_else(|| caps.get(3))
                        .map(|m| m.as_str())
                        .unwrap_or("");
                    let key = raw_key.to_ascii_lowercase();
                    let sep = caps.get(4).map(|m| m.as_str()).unwrap_or("");
                    let is_password = key == "password" || key.ends_with("_password");
                    let unquoted = caps.get(7).is_some();
                    let Some(val_match) =
                        caps.get(5).or_else(|| caps.get(6)).or_else(|| caps.get(7))
                    else {
                        return full.to_string();
                    };
                    let val = val_match.as_str();
                    if val.is_empty() || is_complete_marker(val) {
                        return full.to_string();
                    }
                    if is_password {
                        if unquoted {
                            let next_char = sanitized[full_match.end()..].chars().next();
                            let is_code_var_assign = raw_key == "password"
                                && sep.contains('=')
                                && sep.contains(' ')
                                && next_char == Some(';')
                                && val.len() < 8
                                && val.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
                            let is_ref_before_lifetime =
                                val.starts_with('&') && matches!(next_char, Some('\''));
                            if is_ref_before_lifetime
                                || is_code_var_assign
                                || is_short_non_secret_password_type_or_sentinel(val, sep)
                            {
                                return full.to_string();
                            }
                        }
                    } else if val.len() < 8 {
                        return full.to_string();
                    }
                    rule_hits += 1;
                    let rel_start = val_match.start() - full_match.start();
                    let rel_end = val_match.end() - full_match.start();
                    format!(
                        "{}[REDACTED_SECRET:CREDENTIAL]{}",
                        &full[..rel_start],
                        &full[rel_end..]
                    )
                })
            }
        };
        if rule_hits > 0 {
            total_redacted += rule_hits;
            sanitized = replaced.into_owned();
        }
    }

    if total_redacted > 0 {
        info!(
            "DLP Scrubber redacted {} sensitive secret(s) prior to LLM dispatch",
            total_redacted
        );
    }

    (sanitized, total_redacted)
}

/// Scrubs arbitrary freeform text (PR descriptions, comments, guidelines) and returns the sanitized string.
pub fn scrub_text(text: &str) -> String {
    scrub_diff(text).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scrub_private_keys() {
        let diff = r#"
+-----BEGIN RSA PRIVATE KEY-----
+MIIEowIBAAKCAQEA0Y3L
+-----END RSA PRIVATE KEY-----
"#;
        let (scrubbed, count) = scrub_diff(diff);
        assert_eq!(count, 1);
        assert!(scrubbed.contains("[REDACTED_SECRET:PRIVATE_KEY]"));
        assert!(!scrubbed.contains("MIIEowIBAAKCAQEA0Y3L"));
    }

    #[test]
    fn test_scrub_api_keys() {
        let diff = concat!(
            "\n",
            "+const GITHUB_TOKEN = \"ghp_1234567890abcdefghijklmnopqrstuvwxyz1234\";\n",
            "+const GOOGLE_KEY = \"AIzaSyD-1234567890abcdefghijklmnopqrstu\";\n", // gitleaks:allow
            "+const AWS_KEY = \"AKIA1234567890ABCDEF\";\n",                       // gitleaks:allow
            "+const OPENAI_PROJ = \"sk-proj-1234567890abcdefghijklmnopqrstuvwxyz1234567890\";\n", // gitleaks:allow
        );
        let (scrubbed, count) = scrub_diff(diff);
        assert_eq!(count, 4);
        assert!(scrubbed.contains("[REDACTED_SECRET:GITHUB_TOKEN]"));
        assert!(scrubbed.contains("[REDACTED_SECRET:GOOGLE_API_KEY]"));
        assert!(scrubbed.contains("[REDACTED_SECRET:AWS_ACCESS_KEY]"));
        assert!(scrubbed.contains("[REDACTED_SECRET:OPENAI_KEY]"));
    }

    #[test]
    fn test_scrub_uri_credentials() {
        let diff = r#"+DATABASE_URL="postgres://admin:super_secret_password_123@db.example.com:5432/revue""#;
        let (scrubbed, count) = scrub_diff(diff);
        assert_eq!(count, 1);
        assert!(
            scrubbed.contains(
                "postgres://admin:[REDACTED_SECRET:URI_PASSWORD]@db.example.com:5432/revue"
            )
        );
        assert!(!scrubbed.contains("super_secret_password_123"));
    }

    #[test]
    fn test_scrub_aws_secret_key() {
        let text = "aws_secret_access_key = \"wJalrXUtnFEMI/K7MDENG/bPxRfiCY1234567890\""; // gitleaks:allow
        let (scrubbed, count) = scrub_diff(text);
        assert_eq!(count, 1);
        assert!(scrubbed.contains("aws_secret_access_key = \"[REDACTED_SECRET:AWS_SECRET_KEY]\""));
    }

    #[test]
    fn test_scrub_quoted_json_and_env_assignments() {
        let json_diff = r#"+  "password": "super_secret_cleartext_password_123","#;
        let (scrubbed_json, count) = scrub_diff(json_diff);
        assert_eq!(count, 1);
        assert!(scrubbed_json.contains(r#"+  "password": "[REDACTED_SECRET:CREDENTIAL]","#));

        let phrase_diff = r#"+password: "my secret pass phrase with spaces""#; // gitleaks:allow
        let (scrubbed_phrase, count) = scrub_diff(phrase_diff);
        assert_eq!(count, 1);
        assert_eq!(
            scrubbed_phrase,
            r#"+password: "[REDACTED_SECRET:CREDENTIAL]""#
        );

        let substring_diff = r#"+secret_key: "secret_key_12345678""#; // gitleaks:allow
        let (scrubbed_sub, count) = scrub_diff(substring_diff);
        assert_eq!(count, 1);
        assert_eq!(
            scrubbed_sub,
            r#"+secret_key: "[REDACTED_SECRET:CREDENTIAL]""#
        );

        let token_diff = r#"+token: "custom_auth_token_xyz""#; // gitleaks:allow
        let (scrubbed_token, count) = scrub_diff(token_diff);
        assert_eq!(count, 1);
        assert_eq!(scrubbed_token, r#"+token: "[REDACTED_SECRET:CREDENTIAL]""#);

        let env_diff = "+API_KEY=my_secret_env_token_value_xyz\n"; // gitleaks:allow
        let (scrubbed_env, count) = scrub_diff(env_diff);
        assert_eq!(count, 1);
        assert!(scrubbed_env.contains("+API_KEY=[REDACTED_SECRET:CREDENTIAL]\n"));
    }

    #[test]
    fn test_scrub_text_helper() {
        let text = "PR contains client_secret: 'super_secret_token_12345' in config";
        let clean = scrub_text(text);
        assert!(clean.contains("[REDACTED_SECRET:CREDENTIAL]"));
        assert!(!clean.contains("super_secret_token_12345"));
    }

    #[test]
    fn test_scrub_partial_marker_value() {
        let text = r#"password: "[REDACTED_SECRET:LEAK] and a real secret phrase""#; // gitleaks:allow
        let (clean, count) = scrub_diff(text);
        assert_eq!(count, 1);
        assert_eq!(clean, r#"password: "[REDACTED_SECRET:CREDENTIAL]""#);

        let marker_shaped = r#"password: "[REDACTED_SECRET:x]secret]""#; // gitleaks:allow
        let (clean2, count2) = scrub_diff(marker_shaped);
        assert_eq!(count2, 1);
        assert_eq!(clean2, r#"password: "[REDACTED_SECRET:CREDENTIAL]""#);
    }

    #[test]
    fn test_scrub_multibyte_utf8_and_additional_token_families() {
        let slack = format!("xoxb-{}-{}", "123456789012", "abcdefghijklmnopqrstuvwx");
        let gitlab = format!("glpat-{}", "1234567890abcdefghij");
        let anthropic = format!("sk-ant-api03-{}", "a".repeat(32));
        let jwt = format!(
            "Bearer eyJhbGciOiJIUzI1NiJ9.{}.{}",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0", "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
        );
        let line = format!("+// 🔐 Tokens: {slack} | {gitlab} | {anthropic} | {jwt}\n");

        let (scrubbed, count) = scrub_diff(&line);
        assert_eq!(count, 4, "got {count}: {scrubbed}");
        assert!(scrubbed.contains("🔐 Tokens:"));
        assert!(!scrubbed.contains("abcdefghijklmnopqrstuvwx"));
        assert!(!scrubbed.contains(&gitlab));
        assert!(!scrubbed.contains(&anthropic));
        assert!(!scrubbed.contains("SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"));
    }

    #[test]
    fn test_scrub_unlabelled_private_key_block() {
        let diff = "+-----BEGIN PRIVATE KEY-----\n+MIIEvQIBADANBgkqhkiG9w0BAQE\n+-----END PRIVATE KEY-----\n";
        let (scrubbed, count) = scrub_diff(diff);
        assert_eq!(count, 1);
        assert!(scrubbed.contains("[REDACTED_SECRET:PRIVATE_KEY]"));
        assert!(!scrubbed.contains("MIIEvQIBADANBgkqhkiG9w0BAQE"));
        assert_eq!(scrubbed.lines().count(), diff.lines().count());
        assert!(scrubbed.lines().all(|l| l.starts_with('+')));
    }

    #[test]
    fn test_scrub_quoted_aws_secret_key_and_hyphen_google_key() {
        let json = r#"{"aws_secret_access_key": "wJalrXUtnFEMI/K7MDENG/bPxRfiCY1234567890"}"#; // gitleaks:allow
        let (scrubbed_json, count_aws) = scrub_diff(json);
        assert_eq!(count_aws, 1);
        assert_eq!(
            scrubbed_json,
            r#"{"aws_secret_access_key": "[REDACTED_SECRET:AWS_SECRET_KEY]"}"#
        );

        let google = format!("key = \"AIza{}-\"", "a".repeat(34));
        let (scrubbed_google, count_g) = scrub_diff(&google);
        assert_eq!(count_g, 1);
        assert_eq!(
            scrubbed_google,
            "key = \"[REDACTED_SECRET:GOOGLE_API_KEY]\""
        );
    }

    #[test]
    fn test_scrub_uri_password_with_embedded_at() {
        let uri = "postgres://admin:pass@phrase@db.example:5432/revue?ssl=true";
        let (scrubbed, count) = scrub_diff(uri);
        assert_eq!(count, 1);
        assert_eq!(
            scrubbed,
            "postgres://admin:[REDACTED_SECRET:URI_PASSWORD]@db.example:5432/revue?ssl=true"
        );
        assert!(!scrubbed.contains("phrase"));

        let safe = "https://example.com:8080/path?user=a@b.com";
        let (unchanged, count_safe) = scrub_diff(safe);
        assert_eq!(count_safe, 0);
        assert_eq!(unchanged, safe);

        // URI password matching must not cross JSON string boundaries into adjacent fields.
        let json_adjacent =
            r#"{"url":"postgres://u:firstpass@db","password":"long_prefix@private_suffix"}"#;
        let (scrubbed_adj, count_adj) = scrub_diff(json_adjacent);
        assert_eq!(count_adj, 2);
        assert_eq!(
            scrubbed_adj,
            r#"{"url":"postgres://u:[REDACTED_SECRET:URI_PASSWORD]@db","password":"[REDACTED_SECRET:CREDENTIAL]"}"#
        );
        assert!(!scrubbed_adj.contains("private_suffix"));
    }

    #[test]
    fn test_scrub_single_quoted_escapes_env_suffixes_and_short_passwords() {
        let single_quoted = r#"password = 'ab\\"cd1234'"#;
        let (scrubbed_sq, count_sq) = scrub_diff(single_quoted);
        assert_eq!(count_sq, 1);
        assert_eq!(scrubbed_sq, "password = '[REDACTED_SECRET:CREDENTIAL]'");

        let env_pw = "DB_PASSWORD=custom_secret_123\nFORGEJO_TOKEN=tok_value_987654\n";
        let (scrubbed_env, count_env) = scrub_diff(env_pw);
        assert_eq!(count_env, 2);
        assert!(scrubbed_env.contains("DB_PASSWORD=[REDACTED_SECRET:CREDENTIAL]"));
        assert!(scrubbed_env.contains("FORGEJO_TOKEN=[REDACTED_SECRET:CREDENTIAL]"));

        let short_quoted = r#"password = "hunter2""#;
        let (scrubbed_short_q, count_short_q) = scrub_diff(short_quoted);
        assert_eq!(count_short_q, 1);
        assert_eq!(
            scrubbed_short_q,
            r#"password = "[REDACTED_SECRET:CREDENTIAL]""#
        );

        let short_unquoted = "DB_PASSWORD=abc123\n";
        let (scrubbed_short_u, count_short_u) = scrub_diff(short_unquoted);
        assert_eq!(count_short_u, 1);
        assert_eq!(
            scrubbed_short_u,
            "DB_PASSWORD=[REDACTED_SECRET:CREDENTIAL]\n"
        );

        // Shell command separators must not let an unquoted value swallow a following secret.
        let chained = r#"DB_PASSWORD=abc;API_KEY="super_secret_key_value""#;
        let (scrubbed_chained, count_chained) = scrub_diff(chained);
        assert_eq!(count_chained, 2);
        assert_eq!(
            scrubbed_chained,
            r#"DB_PASSWORD=[REDACTED_SECRET:CREDENTIAL];API_KEY="[REDACTED_SECRET:CREDENTIAL]""#
        );

        // Type declarations, references, and variable assignments stay untouched.
        let types = concat!(
            "pub password: String,\n",
            "fn login<'a>(password: &'a str) {}\n",
            "let x: u8 = 0; // password: u8\n",
            "password = pw;\n",
            "let password = \"\";\n",
            "let max_token = 1000;\n",
        );
        let (scrubbed_types, count_types) = scrub_diff(types);
        assert_eq!(count_types, 0, "unexpected redaction: {scrubbed_types}");
        assert_eq!(scrubbed_types, types);
    }
}
