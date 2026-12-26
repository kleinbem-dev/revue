use super::{
    DiscussionComment, Forge, InlineReviewComment, PrMetadata, build_http_client,
    format_consolidated_review_body, parse_comments_array, parse_pr_metadata_json,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde::Serialize;
use tracing::{info, warn};

pub struct ForgejoClient {
    base_url: String,
    client: reqwest::Client,
    raw_token: Option<String>,
}

#[derive(Serialize)]
struct CreateReviewRequest<'a> {
    body: &'a str,
    event: &'a str,
    comments: Vec<ForgejoReviewComment<'a>>,
}

#[derive(Serialize)]
struct ForgejoReviewComment<'a> {
    path: &'a str,
    new_position: u64,
    body: &'a str,
}

impl ForgejoClient {
    pub fn new(base_url: String, token: Option<String>) -> Result<Self> {
        let clean_url = base_url.trim().trim_end_matches('/').to_string();
        if clean_url.is_empty() {
            return Err(anyhow!(
                "Forgejo/Gitea base URL is empty; set forge.url in .revue.yaml or FORGEJO_URL"
            ));
        }
        let raw_token = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        if raw_token.is_some()
            && reqwest::Url::parse(&clean_url)
                .map_err(|e| anyhow!("Invalid Forgejo/Gitea base URL '{}': {}", clean_url, e))?
                .scheme()
                != "https"
        {
            return Err(anyhow!(
                "Forgejo/Gitea token requires an https:// base URL; refusing to send it over plain HTTP"
            ));
        }
        let auth = raw_token.as_ref().map(|t| format!("token {t}"));
        Ok(Self {
            base_url: clean_url,
            client: build_http_client(auth)?,
            raw_token,
        })
    }
}

#[async_trait]
impl Forge for ForgejoClient {
    async fn git_token(&self, _repo: &str) -> Option<String> {
        self.raw_token.clone()
    }

    fn git_auth_origin(&self) -> Option<String> {
        reqwest::Url::parse(&self.base_url)
            .ok()
            .map(|u| u.origin().ascii_serialization())
    }
    async fn fetch_pr_diff(&self, repo: &str, pr_index: u64) -> Result<String> {
        let url = format!(
            "{}/api/v1/repos/{}/pulls/{}.diff",
            self.base_url, repo, pr_index
        );
        let res = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| anyhow!("Failed to fetch PR diff from {}: {}", url, e))?;

        if !res.status().is_success() {
            return Err(anyhow!(
                "Failed to get diff from Forgejo (status {}): {}",
                res.status(),
                res.text().await.unwrap_or_default()
            ));
        }

        res.text()
            .await
            .map_err(|e| anyhow!("Failed to read diff response: {}", e))
    }

    async fn fetch_pr_metadata(&self, repo: &str, pr_index: u64) -> Result<PrMetadata> {
        let url = format!("{}/api/v1/repos/{}/pulls/{}", self.base_url, repo, pr_index);
        let res = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| anyhow!("Failed to fetch PR metadata from {}: {}", url, e))?;

        if !res.status().is_success() {
            return Err(anyhow!(
                "Failed to get PR metadata from Forgejo (status {}): {}",
                res.status(),
                res.text().await.unwrap_or_default()
            ));
        }

        let val: serde_json::Value = res.json().await?;
        Ok(parse_pr_metadata_json(&val, repo, pr_index))
    }

    async fn fetch_pr_comments(&self, repo: &str, pr_index: u64) -> Result<Vec<DiscussionComment>> {
        // Cap total time spent on optional discussion retrieval so a slow forge or
        // heavily reviewed PR cannot starve shared daemon review permits.
        const TOTAL_COMMENTS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
        const PAGE_LIMIT: usize = 50;
        const MAX_REVIEW_PAGES: usize = 20;
        const MAX_REVIEWS_TO_FETCH: usize = 30;

        let deadline = tokio::time::Instant::now() + TOTAL_COMMENTS_TIMEOUT;
        let mut comments = Vec::new();

        // 1. General issue / PR conversation comments
        let issues_url = format!(
            "{}/api/v1/repos/{}/issues/{}/comments?limit=100",
            self.base_url, repo, pr_index
        );
        if let Ok(Ok(res)) =
            tokio::time::timeout_at(deadline, self.client.get(&issues_url).send()).await
        {
            if res.status().is_success() {
                if let Ok(Ok(val)) =
                    tokio::time::timeout_at(deadline, res.json::<serde_json::Value>()).await
                {
                    comments.extend(parse_comments_array(&val, false));
                }
            } else {
                warn!(
                    "Failed to fetch Forgejo PR #{} issue comments: HTTP {}",
                    pr_index,
                    res.status()
                );
            }
        }

        // 2. Inline review comments via `/pulls/{index}/reviews` -> `/reviews/{id}/comments`.
        // Continue across empty pages while pagination headers indicate more pages, because
        // Forgejo omits other users' pending reviews from a page without shrinking total pages.
        let mut review_ids = Vec::new();
        for page in 1..=MAX_REVIEW_PAGES {
            if tokio::time::Instant::now() >= deadline {
                warn!(
                    "Timed out fetching Forgejo PR #{} review list after {}s",
                    pr_index,
                    TOTAL_COMMENTS_TIMEOUT.as_secs()
                );
                break;
            }
            let reviews_url = format!(
                "{}/api/v1/repos/{}/pulls/{}/reviews?limit={}&page={}",
                self.base_url, repo, pr_index, PAGE_LIMIT, page
            );
            let Ok(Ok(res)) =
                tokio::time::timeout_at(deadline, self.client.get(&reviews_url).send()).await
            else {
                break;
            };
            if !res.status().is_success() {
                warn!(
                    "Failed to fetch Forgejo PR #{} reviews page {}: HTTP {}",
                    pr_index,
                    page,
                    res.status()
                );
                break;
            }
            let has_next_link = res
                .headers()
                .get("link")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|link| link.contains("rel=\"next\""));
            let total_count = res
                .headers()
                .get("x-total-count")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<usize>().ok());

            let Ok(Ok(val)) =
                tokio::time::timeout_at(deadline, res.json::<serde_json::Value>()).await
            else {
                break;
            };
            let Some(arr) = val.as_array() else {
                break;
            };
            for review in arr {
                if let Some(id) = review.get("id").and_then(|v| v.as_u64()) {
                    review_ids.push(id);
                }
            }

            let has_more_by_total = total_count.is_some_and(|total| page * PAGE_LIMIT < total);
            let has_more = if has_next_link || total_count.is_some() {
                has_next_link || has_more_by_total
            } else {
                arr.len() >= PAGE_LIMIT
            };
            if !has_more {
                break;
            }
        }

        let start = review_ids.len().saturating_sub(MAX_REVIEWS_TO_FETCH);
        for &review_id in &review_ids[start..] {
            if tokio::time::Instant::now() >= deadline {
                warn!(
                    "Timed out fetching Forgejo PR #{} inline review comments after {}s",
                    pr_index,
                    TOTAL_COMMENTS_TIMEOUT.as_secs()
                );
                break;
            }
            let review_comments_url = format!(
                "{}/api/v1/repos/{}/pulls/{}/reviews/{}/comments",
                self.base_url, repo, pr_index, review_id
            );
            if let Ok(Ok(res)) =
                tokio::time::timeout_at(deadline, self.client.get(&review_comments_url).send())
                    .await
            {
                if res.status().is_success() {
                    if let Ok(Ok(val)) =
                        tokio::time::timeout_at(deadline, res.json::<serde_json::Value>()).await
                    {
                        comments.extend(parse_comments_array(&val, true));
                    }
                } else {
                    warn!(
                        "Failed to fetch Forgejo PR #{} review {} comments: HTTP {}",
                        pr_index,
                        review_id,
                        res.status()
                    );
                }
            }
        }

        Ok(comments)
    }

    async fn post_review(
        &self,
        repo: &str,
        pr_index: u64,
        summary: &str,
        comments: &[InlineReviewComment],
    ) -> Result<()> {
        let url = format!(
            "{}/api/v1/repos/{}/pulls/{}/reviews",
            self.base_url, repo, pr_index
        );

        let forgejo_comments: Vec<_> = comments
            .iter()
            .map(|c| ForgejoReviewComment {
                path: &c.path,
                new_position: c.line,
                body: &c.body,
            })
            .collect();

        let req = CreateReviewRequest {
            body: summary,
            event: "COMMENT",
            comments: forgejo_comments,
        };

        let res = self
            .client
            .post(&url)
            .json(&req)
            .send()
            .await
            .map_err(|e| anyhow!("Failed to post review to {}: {}", url, e))?;

        if !res.status().is_success() {
            let status = res.status();
            let err_text = res.text().await.unwrap_or_default();

            if (status.as_u16() == 422 || status.as_u16() == 400) && !comments.is_empty() {
                warn!(
                    "Forgejo rejected inline comments (status {}): {}. Retrying with consolidated review body...",
                    status, err_text
                );

                let fallback_body = format_consolidated_review_body(summary, comments);
                let fallback_req = CreateReviewRequest {
                    body: &fallback_body,
                    event: "COMMENT",
                    comments: Vec::new(),
                };

                let fallback_res = self
                    .client
                    .post(&url)
                    .json(&fallback_req)
                    .send()
                    .await
                    .map_err(|e| anyhow!("Failed to post fallback review to Forgejo: {}", e))?;

                if !fallback_res.status().is_success() {
                    return Err(anyhow!(
                        "Forgejo review creation fallback also failed (status {}): {}",
                        fallback_res.status(),
                        fallback_res.text().await.unwrap_or_default()
                    ));
                }

                info!(
                    "Successfully submitted fallback review to Forgejo PR #{}",
                    pr_index
                );
                return Ok(());
            }

            return Err(anyhow!(
                "Forgejo review creation failed (status {}): {}",
                status,
                err_text
            ));
        }

        info!("Successfully submitted review to Forgejo PR #{}", pr_index);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn rejects_plain_http_with_token_but_allows_uncredentialled_http_and_https() {
        assert!(
            ForgejoClient::new(
                "http://git.example.com".to_string(),
                Some("secret-token".to_string())
            )
            .is_err()
        );
        assert!(ForgejoClient::new("http://127.0.0.1:3000".to_string(), None).is_ok());
        assert!(
            ForgejoClient::new(
                "https://git.example.com".to_string(),
                Some("secret-token".to_string())
            )
            .is_ok()
        );
    }

    #[tokio::test]
    async fn fetches_issue_and_paginated_review_inline_comments() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");

                let (extra_headers, body) = if path
                    .starts_with("/api/v1/repos/o/r/issues/7/comments")
                {
                    (
                        "",
                        r#"[{"user":{"username":"alice"},"body":"General PR note"}]"#,
                    )
                } else if path.contains("/pulls/7/reviews?") && path.contains("page=1") {
                    // Empty page 1 with rel="next" header simulates hidden pending reviews.
                    ("Link: <http://example/page=2>; rel=\"next\"\r\n", r#"[]"#)
                } else if path.contains("/pulls/7/reviews?") && path.contains("page=2") {
                    ("", r#"[{"id": 99}]"#)
                } else if path == "/api/v1/repos/o/r/pulls/7/reviews/99/comments" {
                    (
                        "",
                        r#"[{"user":{"login":"bob"},"path":"src/lib.rs","position":12,"body":"Check nil"}]"#,
                    )
                } else {
                    ("", "[]")
                };

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let client = ForgejoClient::new(format!("http://{addr}"), None).unwrap();
        let comments = client.fetch_pr_comments("o/r", 7).await.unwrap();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0].author, "alice");
        assert_eq!(comments[0].body, "General PR note");
        assert_eq!(comments[0].path, None);
        assert_eq!(comments[1].author, "bob");
        assert_eq!(comments[1].path.as_deref(), Some("src/lib.rs"));
        assert_eq!(comments[1].line, Some(12));
        assert_eq!(comments[1].body, "Check nil");

        server.await.unwrap();
    }
}
