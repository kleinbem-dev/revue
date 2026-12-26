//! Request authentication, HMAC webhook signature verification, and repo slug validation.

use super::types::ServerState;
use axum::{
    http::{HeaderMap, StatusCode, header},
    response::Json,
};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tracing::warn;

pub(crate) type HmacSha256 = Hmac<Sha256>;

pub(crate) fn validate_repo_slug(raw: &str) -> Result<&str, &'static str> {
    let repo = raw.trim();
    if repo.is_empty()
        || repo.contains("..")
        || repo.starts_with('/')
        || repo.ends_with('/')
        || repo.contains('\\')
        || repo.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("Invalid repository identifier");
    }
    let segments: Vec<&str> = repo.split('/').collect();
    if !(2..=3).contains(&segments.len())
        || segments.iter().any(|s| {
            s.is_empty()
                || *s == "."
                || *s == ".."
                || !s
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        })
    {
        return Err("Repository must be in 'owner/repo' format");
    }
    Ok(repo)
}

/// Validates `raw` and normalizes optional `host/owner/repo` identifiers to canonical `owner/repo`
/// after verifying the host matches the configured forge.
pub(crate) fn normalize_repo_slug(
    raw: &str,
    config: &crate::config::RevueConfig,
) -> Result<String, &'static str> {
    let repo = validate_repo_slug(raw)?;
    let segments: Vec<&str> = repo.split('/').collect();
    if segments.len() == 2 {
        return Ok(repo.to_string());
    }

    let supplied_host = segments[0];
    let canonical = format!("{}/{}", segments[1], segments[2]);

    let configured_host = {
        let trimmed = config.forge.url.trim();
        if trimmed.is_empty() {
            None
        } else {
            let host = reqwest::Url::parse(trimmed)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .ok_or("Configured forge URL is invalid")?;
            Some(host)
        }
    };

    let host_matches = match config.forge.r#type.trim().to_ascii_lowercase().as_str() {
        // GitHubClient targets api.github.com / github.com; reject custom forge.url hosts
        // instead of accepting a host-qualified slug and silently sending requests to github.com.
        "github" => match configured_host.as_deref() {
            None => supplied_host.eq_ignore_ascii_case("github.com"),
            Some(h) if h.eq_ignore_ascii_case("github.com") => {
                supplied_host.eq_ignore_ascii_case("github.com")
            }
            Some(_) => {
                return Err(
                    "Custom forge.url hosts are not supported for forge.type='github'; only github.com is supported",
                );
            }
        },
        "forgejo" | "gitea" => configured_host
            .as_deref()
            .is_some_and(|h| h.eq_ignore_ascii_case(supplied_host)),
        _ => match configured_host.as_deref() {
            Some(h) => h.eq_ignore_ascii_case(supplied_host),
            None => supplied_host.eq_ignore_ascii_case("github.com"),
        },
    };

    if host_matches {
        Ok(canonical)
    } else {
        Err("Repository host does not match configured forge")
    }
}

/// Enforce API key authentication on protected `/api/*` endpoints.
/// If `api_key` is set in state, require `Authorization: Bearer <key>` or `X-Revue-Key: <key>`.
/// If `api_key` is not configured, permit loopback requests only (`127.0.0.1`, `::1`); reject remote callers.
pub fn check_api_auth(
    headers: &HeaderMap,
    state: &ServerState,
    client_ip: Option<std::net::IpAddr>,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if let Some(configured_key) = &state.api_key {
        let auth_header = headers
            .get(header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .and_then(|s| {
                s.strip_prefix("Bearer ")
                    .or_else(|| s.strip_prefix("bearer "))
            })
            .map(|s| s.trim());

        let custom_header = headers
            .get("x-revue-key")
            .and_then(|h| h.to_str().ok())
            .map(|s| s.trim());

        let provided = auth_header.or(custom_header);
        match provided {
            Some(token)
                if token.len() == configured_key.len()
                    && bool::from(token.as_bytes().ct_eq(configured_key.as_bytes())) =>
            {
                Ok(())
            }
            _ => Err((
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({
                    "error": "Unauthorized: valid API key required in Authorization: Bearer <key> or X-Revue-Key header"
                })),
            )),
        }
    } else {
        // A missing client IP fails closed to prevent unintended exposure behind misconfigured proxies.
        // Canonicalise IPv4-mapped IPv6 addresses (e.g. ::ffff:127.0.0.1) before checking loopback.
        let is_loopback = client_ip.is_some_and(|ip| ip.to_canonical().is_loopback());
        if is_loopback {
            Ok(())
        } else {
            Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "Forbidden: REVUE_API_KEY must be configured for non-loopback access"
                })),
            ))
        }
    }
}

/// Verify HMAC-SHA256 signature from GitHub (`X-Hub-Signature-256`) or Forgejo/Gitea (`X-Gitea-Signature` / `X-Forgejo-Signature`)
pub fn verify_signature(secret: &str, headers: &HeaderMap, body: &[u8]) -> bool {
    let signature_header = headers
        .get("x-hub-signature-256")
        .or_else(|| headers.get("x-forgejo-signature"))
        .or_else(|| headers.get("x-gitea-signature"))
        .and_then(|h| h.to_str().ok());

    let Some(raw_sig) = signature_header else {
        warn!("Webhook signature header missing but webhook_secret is configured");
        return false;
    };

    let hex_sig = raw_sig.strip_prefix("sha256=").unwrap_or(raw_sig).trim();

    let Ok(expected_sig) = hex::decode(hex_sig) else {
        warn!("Failed to decode webhook signature hex string: {}", hex_sig);
        return false;
    };

    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        warn!("Invalid HMAC key length");
        return false;
    };

    mac.update(body);
    if mac.verify_slice(&expected_sig).is_err() {
        warn!("Webhook HMAC signature mismatch");
        return false;
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    pub(crate) fn compute_hmac(secret: &str, body: &[u8]) -> String {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    #[test]
    fn test_github_signature_verification() {
        let secret = "super-secret-key-123";
        let body = b"{\"action\":\"opened\",\"number\":42}";
        let sig = compute_hmac(secret, body);

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-hub-signature-256",
            HeaderValue::from_str(&format!("sha256={}", sig)).unwrap(),
        );

        assert!(verify_signature(secret, &headers, body));
    }

    #[test]
    fn test_forgejo_signature_verification() {
        let secret = "another-secret-456";
        let body = b"{\"action\":\"created\"}";
        let sig = compute_hmac(secret, body);

        let mut headers = HeaderMap::new();
        headers.insert("x-gitea-signature", HeaderValue::from_str(&sig).unwrap());

        assert!(verify_signature(secret, &headers, body));
    }

    #[test]
    fn test_signature_tampered_body_rejected() {
        let secret = "key";
        let body = b"original";
        let sig = compute_hmac(secret, body);

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-hub-signature-256",
            HeaderValue::from_str(&format!("sha256={}", sig)).unwrap(),
        );

        assert!(!verify_signature(secret, &headers, b"tampered"));
    }

    #[test]
    fn test_signature_wrong_key_rejected() {
        let body = b"payload";
        let sig = compute_hmac("correct-key", body);

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-hub-signature-256",
            HeaderValue::from_str(&format!("sha256={}", sig)).unwrap(),
        );

        assert!(!verify_signature("wrong-key", &headers, body));
    }

    #[test]
    fn test_missing_header_rejected() {
        let headers = HeaderMap::new();
        assert!(!verify_signature("secret", &headers, b"payload"));
    }

    #[test]
    fn test_validate_repo_slug() {
        assert_eq!(validate_repo_slug("owner/repo"), Ok("owner/repo"));
        assert_eq!(
            validate_repo_slug("git.example.com/owner/repo"),
            Ok("git.example.com/owner/repo")
        );
        assert!(validate_repo_slug("").is_err());
        assert!(validate_repo_slug("just-repo").is_err());
        assert!(validate_repo_slug("../evil").is_err());
        assert!(validate_repo_slug("/owner/repo").is_err());
        assert!(validate_repo_slug("owner/repo/extra/deep").is_err());
        assert!(validate_repo_slug("C:/x/repo").is_err());
    }

    #[test]
    fn test_normalize_repo_slug_checks_configured_forge_host() {
        let mut cfg = crate::config::RevueConfig::default();
        cfg.forge.r#type = "forgejo".to_string();
        cfg.forge.url = "https://git.example.com".to_string();

        assert_eq!(
            normalize_repo_slug("owner/repo", &cfg),
            Ok("owner/repo".to_string())
        );
        assert_eq!(
            normalize_repo_slug("git.example.com/owner/repo", &cfg),
            Ok("owner/repo".to_string())
        );
        assert!(normalize_repo_slug("other.example.com/owner/repo", &cfg).is_err());

        let mut gh_cfg = crate::config::RevueConfig::default();
        gh_cfg.forge.r#type = "auto".to_string();
        gh_cfg.forge.url = String::new();
        assert_eq!(
            normalize_repo_slug("github.com/owner/repo", &gh_cfg),
            Ok("owner/repo".to_string())
        );
        assert!(normalize_repo_slug("git.example.com/owner/repo", &gh_cfg).is_err());

        let mut ghe_cfg = crate::config::RevueConfig::default();
        ghe_cfg.forge.r#type = "github".to_string();
        ghe_cfg.forge.url = "https://github.corp.example".to_string();
        assert!(normalize_repo_slug("github.corp.example/owner/repo", &ghe_cfg).is_err());
        assert!(normalize_repo_slug("github.com/owner/repo", &ghe_cfg).is_err());

        let mut bad_url_cfg = crate::config::RevueConfig::default();
        bad_url_cfg.forge.r#type = "auto".to_string();
        bad_url_cfg.forge.url = "not-a-valid-url".to_string();
        assert!(normalize_repo_slug("github.com/owner/repo", &bad_url_cfg).is_err());
    }

    #[test]
    fn test_api_auth_with_configured_key() {
        let state = ServerState::new(
            None,
            None,
            Some("secret-token-xyz".to_string()),
            false,
            None,
        );

        let empty_headers = HeaderMap::new();
        assert!(check_api_auth(&empty_headers, &state, None).is_err());

        let mut bearer_headers = HeaderMap::new();
        bearer_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret-token-xyz"),
        );
        assert!(check_api_auth(&bearer_headers, &state, None).is_ok());

        let mut custom_headers = HeaderMap::new();
        custom_headers.insert("x-revue-key", HeaderValue::from_static("secret-token-xyz"));
        assert!(check_api_auth(&custom_headers, &state, None).is_ok());

        let mut wrong_headers = HeaderMap::new();
        wrong_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer bad-token"),
        );
        assert!(check_api_auth(&wrong_headers, &state, None).is_err());
    }

    #[test]
    fn test_api_auth_loopback_restriction() {
        let state = ServerState::new(None, None, None, false, None);
        let headers = HeaderMap::new();

        let loopback_v4: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        assert!(check_api_auth(&headers, &state, Some(loopback_v4)).is_ok());

        let loopback_v6: std::net::IpAddr = "::1".parse().unwrap();
        assert!(check_api_auth(&headers, &state, Some(loopback_v6)).is_ok());

        let mapped_loopback: std::net::IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert!(check_api_auth(&headers, &state, Some(mapped_loopback)).is_ok());

        let mapped_remote: std::net::IpAddr = "::ffff:192.168.1.100".parse().unwrap();
        assert_eq!(
            check_api_auth(&headers, &state, Some(mapped_remote))
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );

        assert_eq!(
            check_api_auth(&headers, &state, None).unwrap_err().0,
            StatusCode::FORBIDDEN
        );

        let remote_ip: std::net::IpAddr = "192.168.1.100".parse().unwrap();
        let res = check_api_auth(&headers, &state, Some(remote_ip));
        assert_eq!(res.unwrap_err().0, StatusCode::FORBIDDEN);
    }
}
