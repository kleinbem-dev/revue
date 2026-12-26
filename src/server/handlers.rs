//! HTTP route handlers for daemon health, status, reviews, feedback, skills, rules, and triggers.

use super::auth::{check_api_auth, normalize_repo_slug};
use super::jobs::spawn_review_job;
use super::types::{
    DaemonMetrics, DaemonStatusResponse, DeleteFeedbackRequest, FeedbackRequest, Finding,
    ProviderStatus, ReviewRecord, ServerState, TriggerRequest,
};
use crate::config::RevueConfig;
use crate::reviewer::is_forgejo_target;
use axum::{
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json, Response},
};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tracing::{error, info, warn};

/// Health check endpoint returning simple plain text confirmation.
pub(crate) async fn health_check() -> impl IntoResponse {
    (StatusCode::OK, "revue daemon is healthy\n")
}

async fn in_memory_metrics(state: &ServerState) -> (u64, u64, u64, u64, String) {
    let reviews = state.reviews.read().await;
    let total = reviews.len() as u64;
    let p1: u64 = reviews.iter().map(|r| r.pass1_candidates as u64).sum();
    let p2: u64 = reviews.iter().map(|r| r.pass2_verified as u64).sum();
    let filt = p1.saturating_sub(p2);
    (total, p1, p2, filt, "$0.00".to_string())
}

/// Returns daemon health, uptime, provider status, and aggregate review telemetry.
pub(crate) async fn get_status(State(state): State<Arc<ServerState>>) -> impl IntoResponse {
    let uptime_secs = state.start_time.elapsed().as_secs();
    let hours = uptime_secs / 3600;
    let mins = (uptime_secs % 3600) / 60;
    let uptime_str = if hours > 0 {
        format!("{}h {}m", hours, mins)
    } else {
        format!("{}m", mins)
    };

    let (total_reviews, pass1, pass2, filtered, cost_saved_str) = if let Some(db) = &state.db {
        match db.get_metrics().await {
            Ok(m) => (
                m.total_reviews as u64,
                m.pass1_candidates as u64,
                m.verified_findings as u64,
                m.pass2_filtered as u64,
                format!("${:.2}", m.total_cost_saved),
            ),
            Err(e) => {
                warn!("Failed to query DB metrics: {}", e);
                in_memory_metrics(&state).await
            }
        }
    } else {
        in_memory_metrics(&state).await
    };

    let metrics = DaemonMetrics {
        total_reviews,
        pass1_candidates: pass1,
        pass2_filtered: filtered,
        verified_findings: pass2,
        avg_cost_saved: cost_saved_str,
        uptime: uptime_str,
    };

    let cfg = RevueConfig::find_and_load(state.config_path.as_deref()).unwrap_or_else(|e| {
        warn!("Failed to load config for provider status: {}", e);
        Default::default()
    });
    let mut providers = Vec::new();
    for name in &cfg.providers.cascade {
        match name.as_str() {
            "antigravity" | "gemini-cli" | "antigravity-cli" => {
                providers.push(ProviderStatus {
                    name: "Antigravity CLI".to_string(),
                    r#type: "cli".to_string(),
                    model: "gemini-2.5-pro / flash".to_string(),
                    status: "configured".to_string(),
                    cost_per_token: "$0 (Subscription)".to_string(),
                    latency_avg: "—".to_string(),
                });
            }
            "mesh-llm" | "mesh" => {
                providers.push(ProviderStatus {
                    name: "Mesh-LLM (Fleet P2P)".to_string(),
                    r#type: "mesh-gpu".to_string(),
                    model: cfg.providers.mesh_llm_model.clone(),
                    status: "configured".to_string(),
                    cost_per_token: "$0 (P2P GPU)".to_string(),
                    latency_avg: "—".to_string(),
                });
            }
            "gemini" | "gemini-api" => {
                let has_key = std::env::var("GEMINI_API_KEY").is_ok()
                    || std::env::var("GOOGLE_API_KEY").is_ok();
                providers.push(ProviderStatus {
                    name: "Gemini API".to_string(),
                    r#type: "api".to_string(),
                    model: cfg.providers.gemini_model.clone(),
                    status: if has_key {
                        "configured".to_string()
                    } else {
                        "unconfigured".to_string()
                    },
                    cost_per_token: "Pay-as-you-go".to_string(),
                    latency_avg: "—".to_string(),
                });
            }
            "ollama" => {
                providers.push(ProviderStatus {
                    name: "Local Ollama".to_string(),
                    r#type: "local".to_string(),
                    model: cfg.providers.ollama_model.clone(),
                    status: "configured".to_string(),
                    cost_per_token: "$0 (Air-gapped)".to_string(),
                    latency_avg: "—".to_string(),
                });
            }
            "claude" | "claude-cli" => {
                providers.push(ProviderStatus {
                    name: "Claude CLI".to_string(),
                    r#type: "cli".to_string(),
                    model: cfg
                        .providers
                        .claude_model
                        .clone()
                        .unwrap_or_else(|| "plan default".to_string()),
                    status: "configured".to_string(),
                    cost_per_token: "Shielded".to_string(),
                    latency_avg: "—".to_string(),
                });
            }
            "openai" | "openai-compat" => {
                let has_key = std::env::var("OPENAI_API_KEY").is_ok();
                providers.push(ProviderStatus {
                    name: "OpenAI-Compatible API".to_string(),
                    r#type: "api".to_string(),
                    model: cfg.providers.openai_model.clone(),
                    status: if has_key {
                        "configured".to_string()
                    } else {
                        "unconfigured".to_string()
                    },
                    cost_per_token: "Pay-as-you-go".to_string(),
                    latency_avg: "—".to_string(),
                });
            }
            other => {
                providers.push(ProviderStatus {
                    name: other.to_string(),
                    r#type: "custom".to_string(),
                    model: "custom".to_string(),
                    status: "configured".to_string(),
                    cost_per_token: "—".to_string(),
                    latency_avg: "—".to_string(),
                });
            }
        }
    }

    let forge_url = {
        let trimmed = cfg.forge.url.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    };

    let persistent = match &state.db {
        Some(db) => db.is_persistent().await,
        None => false,
    };
    Json(DaemonStatusResponse {
        // Without its database the daemon loses every review on restart.
        status: if persistent { "healthy" } else { "degraded" }.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        engine: "revue".to_string(),
        uptime_secs,
        forge_url,
        metrics,
        providers,
        database: if persistent { "persistent" } else { "memory" }.to_string(),
    })
}

/// Returns the list of recent pull request reviews from database and in-memory states.
pub(crate) async fn get_reviews(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err((status, msg)) = check_api_auth(&headers, &state, Some(addr.ip())) {
        return (status, msg).into_response();
    }

    let Some(db) = &state.db else {
        let reviews = state.reviews.read().await;
        return Json(reviews.clone()).into_response();
    };

    let cfg = RevueConfig::find_and_load(state.config_path.as_deref()).unwrap_or_default();

    let db_reviews = match db.list_recent_reviews(50).await {
        Ok(list) => list,
        Err(err) => {
            warn!(
                "Failed to query recent reviews from DB; returning full in-memory cache: {}",
                err
            );
            let reviews = state.reviews.read().await;
            return Json(reviews.clone()).into_response();
        }
    };

    let mut records: Vec<ReviewRecord> = Vec::new();
    let in_memory_records: Vec<ReviewRecord> = {
        let reviews = state.reviews.read().await;
        reviews
            .iter()
            .filter(|r| r.status == "running" || !r.persisted)
            .cloned()
            .collect()
    };
    records.extend(in_memory_records.iter().cloned());

    let repos: Vec<String> = db_reviews.iter().map(|r| r.repo.clone()).collect();
    let feedback_map = db
        .feedback_lookup_for_repos(&repos)
        .await
        .unwrap_or_default();
    for r in db_reviews {
        if in_memory_records.iter().any(|rec| {
            rec.status == "running" && rec.repo == r.repo && rec.pr_number == r.pr_number as u64
        }) {
            continue;
        }
        let mut findings: Vec<Finding> =
            serde_json::from_str(&r.findings_json).unwrap_or_else(|err| {
                warn!("Failed to parse findings for review {}: {}", r.id, err);
                Vec::new()
            });
        for finding in &mut findings {
            if finding.feedback.is_none()
                && let Some(fb) =
                    feedback_map.get(&(r.repo.clone(), finding.file.clone(), finding.title.clone()))
            {
                finding.feedback = Some(fb.clone());
            }
        }
        records.push(ReviewRecord {
            id: r.id.to_string(),
            repo: r.repo.clone(),
            pr_number: r.pr_number as u64,
            title: Some(r.title),
            status: r.status,
            pass1_candidates: r.pass1_candidates as u32,
            pass2_verified: r.verified_findings as u32,
            duration_secs: (r.duration_ms / 1000) as u64,
            provider_used: r.provider_used,
            created_at: r.created_at,
            summary: r.summary,
            forge: if is_forgejo_target(&cfg, &r.repo) {
                "forgejo".to_string()
            } else {
                "github".to_string()
            },
            findings,
            persisted: true,
        });
    }

    if records.is_empty() {
        let reviews = state.reviews.read().await;
        return Json(reviews.clone()).into_response();
    }

    Json(records).into_response()
}

pub(crate) async fn record_finding_feedback(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(req): Json<FeedbackRequest>,
) -> Response {
    if let Err((status, msg)) = check_api_auth(&headers, &state, Some(addr.ip())) {
        return (status, msg).into_response();
    }

    info!(
        "Received feedback '{}' for {} [{}: {}]",
        req.feedback_type, req.repo, req.file_path, req.issue_title
    );

    if let Some(db) = &state.db {
        if let Err(e) = db
            .record_feedback(
                &req.repo,
                &req.file_path,
                &req.issue_title,
                &req.feedback_type,
                req.reason.as_deref(),
            )
            .await
        {
            error!("Failed to record feedback to db: {:?}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "status": "error",
                    "message": format!("Database error: {}", e)
                })),
            )
                .into_response();
        }
    } else {
        const MAX_IN_MEMORY_FEEDBACK: usize = 500;
        let id = state.feedback_seq.fetch_add(1, Ordering::Relaxed);
        let mut feedback = state.feedback.write().await;
        feedback.insert(
            0,
            crate::db::FindingFeedback {
                id,
                repo: req.repo.clone(),
                file_path: req.file_path.clone(),
                issue_title: req.issue_title.clone(),
                feedback_type: req.feedback_type.clone(),
                reason: req.reason.clone(),
                created_at: crate::db::now_rfc3339(),
            },
        );
        feedback.truncate(MAX_IN_MEMORY_FEEDBACK);
    }

    let mut reviews = state.reviews.write().await;
    for review in reviews.iter_mut() {
        if req.review_id.as_deref() == Some(&review.id) || review.repo == req.repo {
            for finding in review.findings.iter_mut() {
                if finding.file == req.file_path && finding.title == req.issue_title {
                    finding.feedback = Some(req.feedback_type.clone());
                }
            }
        }
    }

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "success",
            "message": format!("Feedback '{}' recorded for {}", req.feedback_type, req.issue_title)
        })),
    )
        .into_response()
}

pub(crate) async fn get_all_feedback(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err((status, msg)) = check_api_auth(&headers, &state, Some(addr.ip())) {
        return (status, msg).into_response();
    }

    if let Some(db) = &state.db {
        match db.list_all_feedback(100).await {
            Ok(feedback) => Json(serde_json::json!({
                "status": "success",
                "feedback": feedback
            }))
            .into_response(),
            Err(e) => {
                error!("Failed to query feedback: {:?}", e);
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "status": "error",
                        "feedback": []
                    })),
                )
                    .into_response()
            }
        }
    } else {
        let feedback: Vec<crate::db::FindingFeedback> = state
            .feedback
            .read()
            .await
            .iter()
            .take(100)
            .cloned()
            .collect();
        Json(serde_json::json!({
            "status": "success",
            "feedback": feedback
        }))
        .into_response()
    }
}

pub(crate) async fn delete_feedback_entry(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(req): Json<DeleteFeedbackRequest>,
) -> Response {
    if let Err((status, msg)) = check_api_auth(&headers, &state, Some(addr.ip())) {
        return (status, msg).into_response();
    }

    if let Some(db) = &state.db {
        match db.delete_feedback(req.id).await {
            Ok(true) => (
                StatusCode::OK,
                Json(serde_json::json!({ "status": "success", "message": "Feedback deleted" })),
            )
                .into_response(),
            Ok(false) => (
                StatusCode::NOT_FOUND,
                Json(
                    serde_json::json!({ "status": "not_found", "message": "Feedback ID not found" }),
                ),
            )
                .into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "status": "error", "message": e.to_string() })),
            )
                .into_response(),
        }
    } else {
        let removed_and_replacement = {
            let mut feedback = state.feedback.write().await;
            let Some(pos) = feedback.iter().position(|entry| entry.id == req.id) else {
                return (
                    StatusCode::NOT_FOUND,
                    Json(
                        serde_json::json!({ "status": "not_found", "message": "Feedback ID not found" }),
                    ),
                )
                    .into_response();
            };
            let removed = feedback.remove(pos);
            // `feedback` is stored newest-first, so the first remaining match is the active status.
            let replacement = feedback
                .iter()
                .find(|entry| {
                    entry.repo == removed.repo
                        && entry.file_path == removed.file_path
                        && entry.issue_title == removed.issue_title
                })
                .map(|entry| entry.feedback_type.clone());
            (removed, replacement)
        };
        let (removed, replacement) = removed_and_replacement;
        let mut reviews = state.reviews.write().await;
        for review in reviews.iter_mut() {
            if review.repo == removed.repo {
                for finding in review.findings.iter_mut() {
                    if finding.file == removed.file_path && finding.title == removed.issue_title {
                        finding.feedback = replacement.clone();
                    }
                }
            }
        }
        (
            StatusCode::OK,
            Json(serde_json::json!({ "status": "success", "message": "Feedback deleted" })),
        )
            .into_response()
    }
}

pub(crate) async fn get_available_skills(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    if let Err((status, msg)) = check_api_auth(&headers, &state, Some(addr.ip())) {
        return (status, msg).into_response();
    }

    let cfg = RevueConfig::find_and_load(state.config_path.as_deref()).unwrap_or_default();
    let skills_dir = crate::skills::find_skills_dir(cfg.review.skills_dir.as_deref());
    let skills = crate::skills::list_all_skills(skills_dir.as_deref(), &cfg.review.skills);
    let display_dir = skills_dir.as_ref().map(|dir| {
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
            && let Ok(rel) = dir.strip_prefix(&home)
        {
            return format!("~/{}", rel.display());
        }
        dir.display().to_string()
    });
    Json(serde_json::json!({
        "skills_dir": display_dir,
        "skills": skills
    }))
    .into_response()
}

pub(crate) async fn handle_synthesize_rule(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(mut req): Json<crate::synthesizer::RuleSynthesizeRequest>,
) -> Response {
    if let Err((status, msg)) = check_api_auth(&headers, &state, Some(addr.ip())) {
        return (status, msg).into_response();
    }

    let config = match RevueConfig::find_and_load(state.config_path.as_deref()) {
        Ok(cfg) => cfg,
        Err(e) => {
            error!("Failed to load configuration for rule synthesis: {:#}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(crate::synthesizer::RuleSynthesizeResponse {
                    success: false,
                    rule_id: String::new(),
                    yaml: String::new(),
                    validated: false,
                    saved_path: None,
                    error: Some(format!("Failed to load configuration: {}", e)),
                }),
            )
                .into_response();
        }
    };

    let trimmed_repo = req.repo.trim().to_string();
    let normalized_repo = match normalize_repo_slug(&trimmed_repo, &config) {
        Ok(r) => r,
        Err(err_msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(crate::synthesizer::RuleSynthesizeResponse {
                    success: false,
                    rule_id: String::new(),
                    yaml: String::new(),
                    validated: false,
                    saved_path: None,
                    error: Some(format!(
                        "Invalid or untrusted repository name '{}': {}",
                        req.repo, err_msg
                    )),
                }),
            )
                .into_response();
        }
    };

    // Preserve a validated host-qualified slug when it resolves a local workspace checkout
    // (e.g. $REVUE_WORKSPACE_ROOT/git.example.com/owner/repo); otherwise use canonical owner/repo.
    let resolved_checkout_repo = if crate::synthesizer::resolve_repo_root(&trimmed_repo).is_some() {
        Some(trimmed_repo)
    } else if crate::synthesizer::resolve_repo_root(&normalized_repo).is_some() {
        Some(normalized_repo.clone())
    } else {
        None
    };

    if req.commit && resolved_checkout_repo.is_none() {
        return (
            StatusCode::FORBIDDEN,
            Json(crate::synthesizer::RuleSynthesizeResponse {
                success: false,
                rule_id: String::new(),
                yaml: String::new(),
                validated: false,
                saved_path: None,
                error: Some(format!(
                    "Repository '{}' is not recognized or permitted for local rule persistence",
                    req.repo
                )),
            }),
        )
            .into_response();
    }
    req.repo = resolved_checkout_repo.unwrap_or(normalized_repo);

    let chain = crate::reviewer::build_provider_chain(&config);
    let resp = crate::synthesizer::synthesize_rule(req, &chain).await;
    if resp.success {
        (StatusCode::OK, Json(resp)).into_response()
    } else {
        (StatusCode::UNPROCESSABLE_ENTITY, Json(resp)).into_response()
    }
}

/// Triggers an asynchronous code review for the specified pull request.
pub(crate) async fn trigger_review(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(req): Json<TriggerRequest>,
) -> Response {
    if let Err((status, msg)) = check_api_auth(&headers, &state, Some(addr.ip())) {
        return (status, msg).into_response();
    }

    let cfg = match RevueConfig::find_and_load(state.config_path.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to load configuration for manual trigger: {:#}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": format!("Failed to load configuration: {e}") })),
            )
                .into_response();
        }
    };

    let repo = match normalize_repo_slug(&req.repo, &cfg) {
        Ok(r) => r,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": msg })),
            )
                .into_response();
        }
    };
    if req.pr == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Pull request number must be greater than 0" })),
        )
            .into_response();
    }

    let pr = req.pr;
    let publish = req.publish.unwrap_or(false);
    info!(
        "Received manual review trigger for {} #{} (publish: {})",
        repo, pr, publish
    );

    let started = spawn_review_job(state, repo.clone(), pr, publish, "manual").await;
    let (status_str, message) = if started {
        (
            "queued",
            format!("Review pipeline started for {} #{}", repo, pr),
        )
    } else {
        (
            "already_running",
            format!("Review already in progress for {} #{}", repo, pr),
        )
    };

    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "status": status_str,
            "repo": repo,
            "pr": pr,
            "message": message
        })),
    )
        .into_response()
}
