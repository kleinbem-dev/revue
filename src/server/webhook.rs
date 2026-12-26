//! GitHub and Forgejo/Gitea webhook event ingestion and payload decoding.

use super::auth::{normalize_repo_slug, verify_signature};
use super::jobs::spawn_review_job;
use super::types::ServerState;
use crate::config::RevueConfig;
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::Deserialize;
use std::sync::Arc;
use tracing::{info, warn};

#[derive(Deserialize, Debug)]
struct WebhookPayload {
    action: Option<String>,
    number: Option<u64>,
    pull_request: Option<PullRequestObject>,
    issue: Option<IssueObject>,
    comment: Option<CommentObject>,
    repository: Option<RepositoryObject>,
}

#[derive(Deserialize, Debug)]
struct PullRequestObject {
    number: Option<u64>,
}

#[derive(Deserialize, Debug)]
struct IssueObject {
    number: Option<u64>,
    pull_request: Option<serde_json::Value>,
}

#[derive(Deserialize, Debug)]
struct CommentObject {
    body: Option<String>,
}

#[derive(Deserialize, Debug)]
struct RepositoryObject {
    full_name: Option<String>,
}

/// Handles incoming forge webhook events (push, pull_request, comments).
pub(crate) async fn handle_webhook(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    match &state.webhook_secret {
        Some(secret) if !secret.is_empty() => {
            if !verify_signature(secret, &headers, &body) {
                return (
                    StatusCode::UNAUTHORIZED,
                    "Webhook HMAC signature verification failed\n".to_string(),
                );
            }
        }
        _ => {
            if !state.insecure_webhooks {
                return (
                    StatusCode::UNAUTHORIZED,
                    "Webhook secret is not configured; refusing unauthenticated webhook. Set REVUE_WEBHOOK_SECRET or pass --insecure-webhooks to allow.\n".to_string(),
                );
            }
        }
    }

    let payload: WebhookPayload = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            warn!("Failed to parse webhook JSON payload: {:?}", e);
            return (
                StatusCode::BAD_REQUEST,
                format!("Invalid JSON payload: {}\n", e),
            );
        }
    };

    let event = headers
        .get("x-forgejo-event")
        .or_else(|| headers.get("x-gitea-event"))
        .or_else(|| headers.get("x-github-event"))
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();

    let action = payload.action.as_deref().unwrap_or_default();
    let repo_full_name = payload
        .repository
        .as_ref()
        .and_then(|r| r.full_name.clone());

    let pr_index = if event == "pull_request" {
        if action != "opened"
            && action != "synchronized"
            && action != "synchronize"
            && action != "reopened"
        {
            return (
                StatusCode::OK,
                format!(
                    "Ignored PR action '{}' (only opened/synchronize/reopen)",
                    action
                ),
            );
        }
        payload
            .number
            .or_else(|| payload.pull_request.as_ref().and_then(|pr| pr.number))
    } else if event == "issue_comment" || event == "pull_request_review_comment" {
        if action != "created" {
            return (
                StatusCode::OK,
                format!("Ignored comment action '{}' (only created)", action),
            );
        }

        if event == "issue_comment" {
            let is_pr = payload
                .issue
                .as_ref()
                .and_then(|i| i.pull_request.as_ref())
                .is_some();
            if !is_pr {
                return (
                    StatusCode::OK,
                    "Ignored comment on regular issue (not a pull request)".to_string(),
                );
            }
        }

        let body = payload
            .comment
            .as_ref()
            .and_then(|c| c.body.as_deref())
            .unwrap_or("");
        if !body.contains("@revue") && !body.contains("@nix-revue") {
            return (
                StatusCode::OK,
                "Ignored PR comment (did not mention @revue)".to_string(),
            );
        }

        payload
            .number
            .or_else(|| payload.pull_request.as_ref().and_then(|pr| pr.number))
            .or_else(|| payload.issue.as_ref().and_then(|i| i.number))
    } else {
        return (
            StatusCode::OK,
            format!(
                "Ignored event '{}' (only pull_request, issue_comment, and pull_request_review_comment are handled)",
                event
            ),
        );
    };

    let (pr_num, raw_repo) = match (pr_index, repo_full_name) {
        (Some(num), Some(r)) if num > 0 => (num, r),
        _ => {
            warn!("Webhook missing valid PR number or repository name");
            return (
                StatusCode::BAD_REQUEST,
                "Missing valid PR number or repo name".to_string(),
            );
        }
    };

    let cfg = RevueConfig::find_and_load(state.config_path.as_deref()).unwrap_or_default();
    let repo = match normalize_repo_slug(&raw_repo, &cfg) {
        Ok(r) => r,
        Err(msg) => {
            warn!("Rejected webhook repository '{}': {}", raw_repo, msg);
            return (StatusCode::BAD_REQUEST, msg.to_string());
        }
    };

    info!(
        "Received {} webhook for {} #{} (action: {})",
        event, repo, pr_num, action
    );

    let started = spawn_review_job(state, repo.clone(), pr_num, true, "webhook").await;
    if started {
        (
            StatusCode::ACCEPTED,
            format!("Review queued for {} #{}", repo, pr_num),
        )
    } else {
        (
            StatusCode::ACCEPTED,
            format!("Review already running for {} #{}", repo, pr_num),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_webhook_payload_pr_review_comment() {
        let json_data = r#"{
            "action": "created",
            "comment": { "body": "@revue please re-evaluate this suggestion" },
            "pull_request": { "number": 42 },
            "repository": { "full_name": "owner/nix-config" }
        }"#;
        let payload: WebhookPayload = serde_json::from_str(json_data).unwrap();
        assert_eq!(payload.action.as_deref(), Some("created"));
        assert_eq!(payload.pull_request.unwrap().number, Some(42));
        assert!(payload.comment.unwrap().body.unwrap().contains("@revue"));
        assert_eq!(
            payload.repository.unwrap().full_name.as_deref(),
            Some("owner/nix-config")
        );
    }
}
