use super::{
    DiscussionComment, Forge, InlineReviewComment, PrMetadata, base64_encode, build_http_client,
    format_consolidated_review_body, parse_comments_array, parse_pr_metadata_json,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde::Serialize;
use std::collections::HashMap;
use tokio::sync::RwLock;
use tracing::{info, warn};

const TOKEN_REFRESH_MARGIN_SECS: i64 = 120;
const DEFAULT_API_BASE: &str = "https://api.github.com";

#[derive(Clone)]
struct CachedToken {
    token: String,
    expires_at: i64,
}

struct GitHubAppAuth {
    app_id: String,
    private_key_pem: String,
    installation_ids: RwLock<HashMap<String, u64>>,
    tokens: RwLock<HashMap<String, CachedToken>>,
}

enum GitHubAuth {
    Static(Option<String>),
    App(Box<GitHubAppAuth>),
}

pub struct GitHubClient {
    client: reqwest::Client,
    auth: GitHubAuth,
    #[cfg(test)]
    api_base: String,
}

#[derive(Serialize)]
struct CreateReviewRequest<'a> {
    body: &'a str,
    event: &'a str,
    comments: Vec<GitHubReviewComment<'a>>,
}

#[derive(Serialize)]
struct GitHubReviewComment<'a> {
    path: &'a str,
    line: u64,
    body: &'a str,
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn load_app_credentials() -> Result<Option<(String, String)>> {
    let Some(app_id) = non_empty_env("GITHUB_APP_ID") else {
        return Ok(None);
    };
    if let Some(key_file) = non_empty_env("GITHUB_APP_PRIVATE_KEY_FILE") {
        let pem = std::fs::read_to_string(&key_file).map_err(|e| {
            anyhow!(
                "Failed to read GITHUB_APP_PRIVATE_KEY_FILE '{}': {}",
                key_file,
                e
            )
        })?;
        return Ok(Some((app_id, pem)));
    }
    if let Some(key_or_path) = non_empty_env("GITHUB_APP_PRIVATE_KEY") {
        let pem = if key_or_path.contains("-----BEGIN") {
            key_or_path
        } else {
            std::fs::read_to_string(&key_or_path).map_err(|e| {
                anyhow!(
                    "Failed to read GITHUB_APP_PRIVATE_KEY path '{}': {}",
                    key_or_path,
                    e
                )
            })?
        };
        return Ok(Some((app_id, pem)));
    }
    Ok(None)
}

/// Signs `input` with RS256 in-process: the key never leaves memory.
fn sign_rs256(private_key_pem: &str, input: &[u8]) -> Result<Vec<u8>> {
    use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
    use rustls_pki_types::PrivateKeyDer;
    use rustls_pki_types::pem::PemObject;

    let key = PrivateKeyDer::from_pem_slice(private_key_pem.trim().as_bytes())
        .map_err(|e| anyhow!("GitHub App key is not a PEM private key: {e}"))?;
    let pair = match &key {
        PrivateKeyDer::Pkcs1(k) => RsaKeyPair::from_der(k.secret_pkcs1_der()),
        PrivateKeyDer::Pkcs8(k) => RsaKeyPair::from_pkcs8(k.secret_pkcs8_der()),
        _ => return Err(anyhow!("GitHub App key must be an RSA key")),
    }
    .map_err(|e| anyhow!("Invalid GitHub App RSA key: {e}"))?;
    let mut sig = vec![0; pair.public().modulus_len()];
    pair.sign(
        &RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        input,
        &mut sig,
    )
    .map_err(|_| anyhow!("Signing the GitHub App JWT failed"))?;
    Ok(sig)
}

fn mint_app_jwt(app_id: &str, private_key_pem: &str, now_secs: i64) -> Result<String> {
    let hdr = base64_encode(br#"{"alg":"RS256","typ":"JWT"}"#, true);
    let payload_json = serde_json::json!({
        "iat": now_secs - 30,
        "exp": now_secs + 120,
        "iss": app_id,
    })
    .to_string();
    let payload = base64_encode(payload_json.as_bytes(), true);
    let signing_input = format!("{}.{}", hdr, payload);
    let sig = sign_rs256(private_key_pem, signing_input.as_bytes())?;
    Ok(format!("{}.{}", signing_input, base64_encode(&sig, true)))
}

impl GitHubClient {
    pub fn new(token: Option<String>) -> Result<Self> {
        let auth = if let Some((app_id, private_key_pem)) = load_app_credentials()? {
            info!(
                "GitHub forge configured with GitHub App auth (app_id={})",
                app_id
            );
            GitHubAuth::App(Box::new(GitHubAppAuth {
                app_id,
                private_key_pem,
                installation_ids: RwLock::new(HashMap::new()),
                tokens: RwLock::new(HashMap::new()),
            }))
        } else {
            let resolved = token
                .or_else(|| std::env::var("GITHUB_TOKEN").ok())
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
            GitHubAuth::Static(resolved)
        };
        Ok(Self {
            client: build_http_client(None)?,
            auth,
            #[cfg(test)]
            api_base: DEFAULT_API_BASE.to_string(),
        })
    }

    fn api_base(&self) -> &str {
        #[cfg(test)]
        {
            &self.api_base
        }
        #[cfg(not(test))]
        {
            DEFAULT_API_BASE
        }
    }

    #[cfg(test)]
    fn with_api_base(api_base: impl Into<String>, token: Option<String>) -> Result<Self> {
        let resolved = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        Ok(Self {
            client: build_http_client(None)?,
            auth: GitHubAuth::Static(resolved),
            api_base: api_base.into().trim_end_matches('/').to_string(),
        })
    }

    async fn resolve_token(&self, repo: &str) -> Result<Option<String>> {
        match &self.auth {
            GitHubAuth::Static(tok) => Ok(tok.clone()),
            GitHubAuth::App(app) => {
                let GitHubAppAuth {
                    app_id,
                    private_key_pem,
                    installation_ids,
                    tokens,
                } = app.as_ref();
                let owner = repo.split('/').next().unwrap_or(repo);
                let now = jiff::Timestamp::now().as_second();
                if let Some(cached) = tokens.read().await.get(owner)
                    && now + TOKEN_REFRESH_MARGIN_SECS < cached.expires_at
                {
                    return Ok(Some(cached.token.clone()));
                }

                let jwt = mint_app_jwt(app_id, private_key_pem, now)?;
                let installation_id =
                    if let Some(id) = installation_ids.read().await.get(owner).copied() {
                        id
                    } else {
                        let inst_url = format!("{}/repos/{}/installation", self.api_base(), repo);
                        let res = self
                            .client
                            .get(&inst_url)
                            .header("Authorization", format!("Bearer {}", jwt))
                            .header("Accept", "application/vnd.github+json")
                            .send()
                            .await
                            .map_err(|e| {
                                anyhow!(
                                    "Failed to look up GitHub App installation for {}: {}",
                                    repo,
                                    e
                                )
                            })?;
                        if !res.status().is_success() {
                            return Err(anyhow!(
                                "GitHub App installation lookup failed for {} (status {}): {}",
                                repo,
                                res.status(),
                                res.text().await.unwrap_or_default()
                            ));
                        }
                        let val: serde_json::Value = res.json().await?;
                        let id = val.get("id").and_then(|v| v.as_u64()).ok_or_else(|| {
                            anyhow!("Missing installation id in GitHub response for {}", repo)
                        })?;
                        installation_ids.write().await.insert(owner.to_string(), id);
                        id
                    };

                let token_url = format!(
                    "{}/app/installations/{}/access_tokens",
                    self.api_base(),
                    installation_id
                );
                let res = self
                    .client
                    .post(&token_url)
                    .header("Authorization", format!("Bearer {}", jwt))
                    .header("Accept", "application/vnd.github+json")
                    .send()
                    .await
                    .map_err(|e| anyhow!("Failed to mint GitHub App installation token: {}", e))?;
                if !res.status().is_success() {
                    return Err(anyhow!(
                        "GitHub App access_tokens failed for {} (status {}): {}",
                        repo,
                        res.status(),
                        res.text().await.unwrap_or_default()
                    ));
                }
                let val: serde_json::Value = res.json().await?;
                let token = val
                    .get("token")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .ok_or_else(|| {
                        anyhow!("Missing installation token in GitHub response for {}", repo)
                    })?;
                let expires_at = val
                    .get("expires_at")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<jiff::Timestamp>().ok())
                    .map(|t| t.as_second())
                    .unwrap_or(now + 3300);

                tokens.write().await.insert(
                    owner.to_string(),
                    CachedToken {
                        token: token.clone(),
                        expires_at,
                    },
                );
                Ok(Some(token))
            }
        }
    }

    async fn authed_request(
        &self,
        method: reqwest::Method,
        url: &str,
        repo: &str,
    ) -> Result<reqwest::RequestBuilder> {
        let mut req = self.client.request(method, url);
        if let Some(tok) = self.resolve_token(repo).await? {
            req = req.header("Authorization", format!("Bearer {}", tok));
        }
        Ok(req)
    }
}

#[async_trait]
impl Forge for GitHubClient {
    async fn fetch_pr_diff(&self, repo: &str, pr_index: u64) -> Result<String> {
        let url = format!("{}/repos/{}/pulls/{}", self.api_base(), repo, pr_index);
        let res = self
            .authed_request(reqwest::Method::GET, &url, repo)
            .await?
            .header("Accept", "application/vnd.github.v3.diff")
            .send()
            .await
            .map_err(|e| anyhow!("Failed to fetch PR diff from GitHub: {}", e))?;

        if !res.status().is_success() {
            return Err(anyhow!(
                "Failed to get diff from GitHub (status {}): {}",
                res.status(),
                res.text().await.unwrap_or_default()
            ));
        }

        res.text()
            .await
            .map_err(|e| anyhow!("Failed to read diff: {}", e))
    }

    async fn fetch_pr_metadata(&self, repo: &str, pr_index: u64) -> Result<PrMetadata> {
        let url = format!("{}/repos/{}/pulls/{}", self.api_base(), repo, pr_index);
        let res = self
            .authed_request(reqwest::Method::GET, &url, repo)
            .await?
            .send()
            .await
            .map_err(|e| anyhow!("Failed to fetch PR metadata from GitHub: {}", e))?;

        if !res.status().is_success() {
            return Err(anyhow!(
                "Failed to get PR metadata from GitHub (status {}): {}",
                res.status(),
                res.text().await.unwrap_or_default()
            ));
        }

        let val: serde_json::Value = res.json().await?;
        Ok(parse_pr_metadata_json(&val, repo, pr_index))
    }

    async fn fetch_pr_comments(&self, repo: &str, pr_index: u64) -> Result<Vec<DiscussionComment>> {
        let mut comments = Vec::new();
        for (endpoint, include_loc) in [("pulls", true), ("issues", false)] {
            let url = format!(
                "{}/repos/{}/{}/{}/comments?per_page=100",
                self.api_base(),
                repo,
                endpoint,
                pr_index
            );
            if let Ok(req) = self.authed_request(reqwest::Method::GET, &url, repo).await
                && let Ok(res) = req.send().await
                && res.status().is_success()
                && let Ok(val) = res.json::<serde_json::Value>().await
            {
                comments.extend(parse_comments_array(&val, include_loc));
            }
        }
        Ok(comments)
    }

    async fn git_token(&self, repo: &str) -> Option<String> {
        match self.resolve_token(repo).await {
            Ok(tok) => tok,
            Err(e) => {
                warn!("Failed to resolve GitHub git_token for {}: {}", repo, e);
                None
            }
        }
    }

    fn git_auth_origin(&self) -> Option<String> {
        Some("https://github.com".to_string())
    }

    async fn post_review(
        &self,
        repo: &str,
        pr_index: u64,
        summary: &str,
        comments: &[InlineReviewComment],
    ) -> Result<()> {
        let url = format!(
            "{}/repos/{}/pulls/{}/reviews",
            self.api_base(),
            repo,
            pr_index
        );

        let gh_comments: Vec<_> = comments
            .iter()
            .map(|c| GitHubReviewComment {
                path: &c.path,
                line: c.line,
                body: &c.body,
            })
            .collect();

        let req = CreateReviewRequest {
            body: summary,
            event: "COMMENT",
            comments: gh_comments,
        };

        let res = self
            .authed_request(reqwest::Method::POST, &url, repo)
            .await?
            .json(&req)
            .send()
            .await
            .map_err(|e| anyhow!("Failed to post review to GitHub: {}", e))?;

        if !res.status().is_success() {
            let status = res.status();
            let err_text = res.text().await.unwrap_or_default();

            // Retry as a consolidated body when GitHub rejects inline line positions with 422.
            if status.as_u16() == 422 && !comments.is_empty() {
                warn!(
                    "GitHub rejected inline comments with 422 on PR #{}: {}. Retrying with consolidated review body...",
                    pr_index, err_text
                );

                let fallback_body = format_consolidated_review_body(summary, comments);
                let fallback_req = CreateReviewRequest {
                    body: &fallback_body,
                    event: "COMMENT",
                    comments: Vec::new(),
                };

                let fallback_res = self
                    .authed_request(reqwest::Method::POST, &url, repo)
                    .await?
                    .json(&fallback_req)
                    .send()
                    .await
                    .map_err(|e| anyhow!("Failed to post fallback review to GitHub: {}", e))?;

                if !fallback_res.status().is_success() {
                    return Err(anyhow!(
                        "GitHub review creation fallback also failed (status {}): {}",
                        fallback_res.status(),
                        fallback_res.text().await.unwrap_or_default()
                    ));
                }

                info!(
                    "Successfully submitted fallback review to GitHub PR #{}",
                    pr_index
                );
                return Ok(());
            }

            return Err(anyhow!(
                "GitHub review creation failed (status {}): {}",
                status,
                err_text
            ));
        }

        info!("Successfully submitted review to GitHub PR #{}", pr_index);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encode_matches_rfc4648() {
        assert_eq!(base64_encode(b"foobar", false), "Zm9vYmFy");
        assert_eq!(base64_encode(b"foo", false), "Zm9v");
        assert_eq!(base64_encode(b"f", false), "Zg==");
        assert_eq!(base64_encode(b"f", true), "Zg");
        assert_eq!(
            base64_encode(br#"{"alg":"RS256","typ":"JWT"}"#, true),
            "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9"
        );
    }

    /// A fresh RSA key in PEM, or `None` without openssl (ring can't generate RSA keys).
    fn generated_rsa_pem(extra: &[&str]) -> Option<String> {
        let out = std::process::Command::new("openssl")
            .arg("genrsa")
            .args(extra)
            .arg("2048")
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).expect("PEM is ASCII"))
    }

    #[test]
    fn app_jwt_is_signed_in_process_with_pkcs1_and_pkcs8_keys() {
        use ring::signature::{KeyPair, RSA_PKCS1_2048_8192_SHA256, RsaKeyPair, UnparsedPublicKey};
        use rustls_pki_types::PrivateKeyDer;
        use rustls_pki_types::pem::PemObject;

        for (extra, header) in [
            (&["-traditional"][..], "BEGIN RSA PRIVATE KEY"),
            (&[][..], "BEGIN PRIVATE KEY"),
        ] {
            let Some(pem) = generated_rsa_pem(extra) else {
                eprintln!("skipping: no openssl to generate a test key");
                return;
            };
            assert!(pem.contains(header), "{pem:.40}");

            let jwt = mint_app_jwt("42", &pem, 1_700_000_000).unwrap();
            let (input, sig) = jwt.rsplit_once('.').unwrap();
            let sig = {
                let std_b64 = sig.replace('-', "+").replace('_', "/");
                decode_b64(&std_b64)
            };
            let public = match PrivateKeyDer::from_pem_slice(pem.as_bytes()).unwrap() {
                PrivateKeyDer::Pkcs1(k) => RsaKeyPair::from_der(k.secret_pkcs1_der()),
                PrivateKeyDer::Pkcs8(k) => RsaKeyPair::from_pkcs8(k.secret_pkcs8_der()),
                _ => panic!("not RSA"),
            }
            .unwrap()
            .public_key()
            .as_ref()
            .to_vec();
            UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, public)
                .verify(input.as_bytes(), &sig)
                .expect("signature verifies with the key's public half");
        }
    }

    #[test]
    fn a_non_pem_app_key_is_an_error() {
        let err = mint_app_jwt("42", "not a key", 0).unwrap_err().to_string();
        assert!(err.contains("PEM"), "{err}");
    }

    fn decode_b64(s: &str) -> Vec<u8> {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = Vec::new();
        let (mut acc, mut bits) = (0u32, 0);
        for c in s.bytes().filter(|c| *c != b'=') {
            let v = ALPHABET.iter().position(|a| *a == c).expect("base64 char") as u32;
            acc = (acc << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1 << bits) - 1;
            }
        }
        out
    }

    #[tokio::test]
    async fn static_token_falls_back_when_no_app_env() {
        let client = GitHubClient {
            client: build_http_client(None).unwrap(),
            auth: GitHubAuth::Static(Some("  tok-123  ".trim().to_string())),
            api_base: DEFAULT_API_BASE.to_string(),
        };
        assert_eq!(
            client.git_token("kleinbem/nix-config").await.as_deref(),
            Some("tok-123")
        );
    }

    #[derive(Debug)]
    struct RecordedRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: String,
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> RecordedRequest {
        use tokio::io::AsyncReadExt;

        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).await.expect("read request headers");
            assert!(n > 0, "unexpected EOF while reading HTTP request headers");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };

        let head_str = String::from_utf8_lossy(&buf[..header_end]);
        let mut lines = head_str.split("\r\n");
        let request_line = lines.next().unwrap_or("");
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();

        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        let content_len = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = stream.read(&mut chunk).await.expect("read request body");
            assert!(
                n > 0,
                "unexpected EOF while reading HTTP request body: got {} of {} bytes",
                buf.len() - header_end,
                content_len
            );
            buf.extend_from_slice(&chunk[..n]);
        }

        let body_end = (header_end + content_len).min(buf.len());
        let body = String::from_utf8_lossy(&buf[header_end..body_end]).to_string();
        RecordedRequest {
            method,
            path,
            headers,
            body,
        }
    }

    async fn spawn_mock_github(
        responses: Vec<(&'static str, &'static str, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<RecordedRequest>>) {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut recorded = Vec::with_capacity(responses.len());
            for (status, content_type, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut stream).await;
                recorded.push(req);
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
            recorded
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn fetch_pr_diff_sends_headers_and_surfaces_http_errors() {
        let diff_body = "diff --git a/a.rs b/a.rs\n+pub fn x() {}\n";
        let (base, server) = spawn_mock_github(vec![
            ("200 OK", "text/plain", diff_body),
            (
                "404 Not Found",
                "application/json",
                r#"{"message":"Not Found"}"#,
            ),
        ])
        .await;

        let client = GitHubClient::with_api_base(base, Some("ghp_secret".to_string())).unwrap();

        let diff = client.fetch_pr_diff("acme/widget", 12).await.unwrap();
        assert_eq!(diff, diff_body);

        let err = client.fetch_pr_diff("acme/widget", 99).await.unwrap_err();
        assert!(err.to_string().contains("404"), "unexpected error: {err}");

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method, "GET");
        assert_eq!(reqs[0].path, "/repos/acme/widget/pulls/12");
        assert_eq!(
            reqs[0].headers.get("authorization").map(String::as_str),
            Some("Bearer ghp_secret")
        );
        assert_eq!(
            reqs[0].headers.get("accept").map(String::as_str),
            Some("application/vnd.github.v3.diff")
        );
    }

    #[tokio::test]
    async fn fetch_pr_metadata_parses_json_and_surfaces_http_errors() {
        let meta_json = r#"{
            "title": "Harden parser",
            "body": "Fixes boundary check",
            "draft": true,
            "user": {"login": "alice"},
            "head": {"sha": "abc123", "ref": "feat/harden"},
            "base": {"ref": "main"},
            "labels": [{"name": "security"}, {"name": "rust"}]
        }"#;
        let (base, server) = spawn_mock_github(vec![
            ("200 OK", "application/json", meta_json),
            ("500 Internal Server Error", "text/plain", "boom"),
        ])
        .await;

        let client = GitHubClient::with_api_base(base, Some("tok".to_string())).unwrap();

        let meta = client.fetch_pr_metadata("acme/widget", 7).await.unwrap();
        assert_eq!(meta.title, "Harden parser");
        assert_eq!(meta.description, "Fixes boundary check");
        assert_eq!(meta.author, "alice");
        assert_eq!(meta.head_sha, "abc123");
        assert_eq!(meta.head_ref, "feat/harden");
        assert_eq!(meta.base_ref, "main");
        assert_eq!(meta.labels, vec!["security", "rust"]);
        assert!(meta.is_draft);
        assert_eq!(meta.repo, "acme/widget");
        assert_eq!(meta.pr_number, 7);

        let err = client
            .fetch_pr_metadata("acme/widget", 7)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"), "unexpected error: {err}");

        let reqs = server.await.unwrap();
        assert_eq!(reqs[0].path, "/repos/acme/widget/pulls/7");
    }

    #[tokio::test]
    async fn fetch_pr_comments_combines_pull_and_issue_comments_and_tolerates_partial_failure() {
        let pulls_comments =
            r#"[{"user":{"login":"bob"},"path":"src/lib.rs","line":42,"body":"Check bounds"}]"#;
        let issues_comments = r#"[{"user":{"login":"carol"},"body":"Looks good overall"}]"#;
        let (base, server) = spawn_mock_github(vec![
            ("200 OK", "application/json", pulls_comments),
            ("200 OK", "application/json", issues_comments),
            ("500 Internal Server Error", "text/plain", "fail pulls"),
            ("200 OK", "application/json", issues_comments),
        ])
        .await;

        let client = GitHubClient::with_api_base(base, None).unwrap();

        let comments = client.fetch_pr_comments("acme/widget", 5).await.unwrap();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0].author, "bob");
        assert_eq!(comments[0].path.as_deref(), Some("src/lib.rs"));
        assert_eq!(comments[0].line, Some(42));
        assert_eq!(comments[0].body, "Check bounds");
        assert_eq!(comments[1].author, "carol");
        assert_eq!(comments[1].path, None);
        assert_eq!(comments[1].line, None);
        assert_eq!(comments[1].body, "Looks good overall");

        // When pulls comments endpoint fails, issue comments are still collected.
        let partial = client.fetch_pr_comments("acme/widget", 5).await.unwrap();
        assert_eq!(partial.len(), 1);
        assert_eq!(partial[0].author, "carol");

        let reqs = server.await.unwrap();
        assert_eq!(
            reqs[0].path,
            "/repos/acme/widget/pulls/5/comments?per_page=100"
        );
        assert_eq!(
            reqs[1].path,
            "/repos/acme/widget/issues/5/comments?per_page=100"
        );
    }

    #[tokio::test]
    async fn post_review_inline_success_and_422_consolidated_fallback() {
        let (base, server) = spawn_mock_github(vec![
            // 1. Direct inline review succeeds
            ("200 OK", "application/json", r#"{"id":1}"#),
            // 2. Inline review returns 422 -> fallback consolidated body succeeds
            (
                "422 Unprocessable Entity",
                "application/json",
                r#"{"message":"Line could not be resolved"}"#,
            ),
            ("200 OK", "application/json", r#"{"id":2}"#),
            // 3. Inline review returns 422 and fallback fails with 500
            (
                "422 Unprocessable Entity",
                "application/json",
                r#"{"message":"Invalid line"}"#,
            ),
            ("500 Internal Server Error", "text/plain", "fallback boom"),
            // 4. Non-422 error fails without fallback retry
            (
                "403 Forbidden",
                "application/json",
                r#"{"message":"Forbidden"}"#,
            ),
            // 5. 422 with empty comments fails without fallback retry
            (
                "422 Unprocessable Entity",
                "application/json",
                r#"{"message":"Validation failed"}"#,
            ),
        ])
        .await;

        let client = GitHubClient::with_api_base(base, Some("tok-post".to_string())).unwrap();
        let inline = vec![InlineReviewComment {
            path: "src/main.rs".to_string(),
            line: 17,
            body: "Avoid unwrap here".to_string(),
        }];

        // 1. Direct inline success
        client
            .post_review("acme/widget", 10, "Summary text", &inline)
            .await
            .unwrap();

        // 2. 422 triggers consolidated fallback
        client
            .post_review("acme/widget", 10, "Summary text", &inline)
            .await
            .unwrap();

        // 3. Fallback failure surfaces error
        let fallback_err = client
            .post_review("acme/widget", 10, "Summary text", &inline)
            .await
            .unwrap_err();
        assert!(
            fallback_err.to_string().contains("fallback also failed"),
            "unexpected error: {fallback_err}"
        );

        // 4. Non-422 failure does not retry
        let forbidden_err = client
            .post_review("acme/widget", 10, "Summary text", &inline)
            .await
            .unwrap_err();
        assert!(
            forbidden_err.to_string().contains("403"),
            "unexpected error: {forbidden_err}"
        );

        // 5. 422 with empty comments does not retry
        let empty_422_err = client
            .post_review("acme/widget", 10, "Summary text", &[])
            .await
            .unwrap_err();
        assert!(
            empty_422_err.to_string().contains("422"),
            "unexpected error: {empty_422_err}"
        );

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 7);
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].path, "/repos/acme/widget/pulls/10/reviews");

        let direct_payload: serde_json::Value = serde_json::from_str(&reqs[0].body).unwrap();
        assert_eq!(direct_payload["event"], "COMMENT");
        assert_eq!(direct_payload["body"], "Summary text");
        assert_eq!(direct_payload["comments"][0]["path"], "src/main.rs");
        assert_eq!(direct_payload["comments"][0]["line"], 17);

        let fallback_payload: serde_json::Value = serde_json::from_str(&reqs[2].body).unwrap();
        assert_eq!(fallback_payload["event"], "COMMENT");
        assert_eq!(fallback_payload["comments"], serde_json::json!([]));
        let fallback_body = fallback_payload["body"].as_str().unwrap();
        assert!(fallback_body.contains("Summary text"));
        assert!(fallback_body.contains("src/main.rs:17"));
        assert!(fallback_body.contains("Avoid unwrap here"));
    }
}
