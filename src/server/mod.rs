//! Axum HTTP daemon serving the review API, web dashboard, and webhook receiver.

pub mod auth;
mod handlers;
mod jobs;
pub mod types;
mod webhook;

pub use auth::{check_api_auth, verify_signature};
pub use types::{
    DaemonMetrics, DaemonStatusResponse, DeleteFeedbackRequest, FeedbackRequest, Finding,
    PendingFollowUp, ProviderStatus, ReviewRecord, ServerState, TriggerRequest,
};

use crate::config::RevueConfig;
use anyhow::{Context, Result};
use axum::{
    Router,
    extract::Request,
    http::{HeaderName, HeaderValue, Method, header},
    middleware::{self, Next},
    response::{Html, Response},
    routing::{get, post},
};
use handlers::{
    delete_feedback_entry, get_all_feedback, get_available_skills, get_reviews, get_status,
    handle_synthesize_rule, health_check, record_finding_feedback, trigger_review,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};
use tracing::{info, warn};
use webhook::handle_webhook;

/// Opens the database. A URL that was set (flag or `DATABASE_URL`) must open: reviews and
/// feedback would otherwise vanish on restart unnoticed. Only the built-in default falls
/// back to memory, and `/api/status` reports that.
async fn open_database(database_url: Option<&str>) -> Result<Option<crate::db::DbPool>> {
    // clap only reads DATABASE_URL when the flag is absent, not when it is blank.
    let env_url = std::env::var("DATABASE_URL").ok();
    let explicit = database_url
        .filter(|u| !u.trim().is_empty())
        .or_else(|| env_url.as_deref().filter(|u| !u.trim().is_empty()));
    if let Some(url) = explicit {
        crate::sandbox::set_database_url(url);
        let pool = crate::db::DbPool::connect(url)
            .await
            .context("Cannot open the configured database (DATABASE_URL / --database-url)")?;
        return Ok(Some(pool));
    }
    let url = crate::db::default_database_url();
    crate::sandbox::set_database_url(&url);
    match crate::db::DbPool::connect(&url).await {
        Ok(pool) => Ok(Some(pool)),
        Err(e) => {
            warn!(
                "Running without persistent database (error: {:#}). Falling back to in-memory store: reviews and feedback are lost on restart.",
                e
            );
            Ok(None)
        }
    }
}

async fn add_cache_headers(req: Request, next: Next) -> Response {
    let uri = req.uri().path().to_string();
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    if uri.starts_with("/_app/immutable/") {
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    } else {
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache, no-store, must-revalidate"),
        );
        headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        headers.insert(header::EXPIRES, HeaderValue::from_static("0"));
    }
    res
}

fn build_api_router(state: Arc<ServerState>, cors: CorsLayer) -> Router {
    Router::new()
        .route("/health", get(health_check))
        .route("/webhook", post(handle_webhook))
        .route("/api/status", get(get_status))
        .route("/api/reviews", get(get_reviews))
        .route("/api/trigger", post(trigger_review))
        .route(
            "/api/feedback",
            get(get_all_feedback).post(record_finding_feedback),
        )
        .route("/api/feedback/delete", post(delete_feedback_entry))
        .route("/api/skills", get(get_available_skills))
        .route("/api/rules/synthesize", post(handle_synthesize_rule))
        .layer(cors)
        .with_state(state)
}

fn resolve_bind_addr(cli_listen: Option<&str>, config_bind: &str) -> String {
    cli_listen
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let trimmed = config_bind.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        })
        .unwrap_or("127.0.0.1:8383")
        .to_string()
}

/// Starts the HTTP daemon serving the review API, web dashboard, and webhook receiver.
pub async fn run_daemon(
    listen: Option<&str>,
    config_path: Option<&str>,
    webhook_secret: Option<&str>,
    static_dir: Option<&str>,
    database_url: Option<&str>,
    api_key: Option<&str>,
    insecure_webhooks: bool,
) -> Result<()> {
    let loaded_cfg =
        RevueConfig::find_and_load(config_path).with_context(|| match config_path {
            Some(path) => format!("Failed to load configuration from '{path}'"),
            None => "Failed to load configuration".to_string(),
        })?;
    let bind_addr = resolve_bind_addr(listen, &loaded_cfg.server.bind);
    let non_blank = |s: &str| !s.trim().is_empty();

    let resolved_secret = webhook_secret
        .filter(|s| non_blank(s))
        .map(str::to_string)
        .or_else(|| {
            loaded_cfg
                .forge
                .webhook_secret
                .clone()
                .filter(|s| non_blank(s))
        })
        .or_else(|| {
            std::env::var("REVUE_WEBHOOK_SECRET")
                .ok()
                .filter(|s| non_blank(s))
        });

    let resolved_insecure = insecure_webhooks || loaded_cfg.server.insecure_webhooks;

    if resolved_secret.is_some() {
        info!("Webhook HMAC-SHA256 signature verification is ENABLED");
    } else if resolved_insecure {
        warn!(
            "Webhook signature verification is DISABLED (--insecure-webhooks enabled). Insecure mode!"
        );
    } else {
        info!(
            "Webhook secret is not configured; incoming webhooks will fail closed (401 Unauthorized). Set REVUE_WEBHOOK_SECRET or pass --insecure-webhooks to allow."
        );
    }

    let resolved_api_key = api_key
        .filter(|k| non_blank(k))
        .map(str::to_string)
        .or_else(|| loaded_cfg.server.api_key.clone().filter(|k| non_blank(k)))
        .or_else(|| std::env::var("REVUE_API_KEY").ok().filter(|k| non_blank(k)));

    if resolved_api_key.is_some() {
        info!("API authentication is ENABLED (valid API key required for protected /api routes)");
    } else {
        info!(
            "API key is not configured; protected /api routes restricted to loopback (127.0.0.1 / ::1) clients only."
        );
    }

    crate::sandbox::set_config_path(config_path);
    let db = open_database(database_url).await?;

    let state = Arc::new(ServerState::new(
        config_path.map(|s| s.to_string()),
        resolved_secret,
        resolved_api_key,
        resolved_insecure,
        db,
    ));

    let mut allowed_origins: Vec<HeaderValue> = Vec::new();
    for origin in &loaded_cfg.server.cors_origins {
        if let Ok(val) = origin.parse::<HeaderValue>() {
            allowed_origins.push(val);
        }
    }
    for origin in &[
        "http://localhost:8383",
        "http://127.0.0.1:8383",
        "http://localhost:5173",
        "http://127.0.0.1:5173",
    ] {
        if let Ok(val) = origin.parse::<HeaderValue>()
            && !allowed_origins.contains(&val)
        {
            allowed_origins.push(val);
        }
    }

    let cors = CorsLayer::new()
        .allow_origin(allowed_origins)
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            HeaderName::from_static("x-revue-key"),
            HeaderName::from_static("x-forgejo-event"),
            HeaderName::from_static("x-gitea-event"),
            HeaderName::from_static("x-github-event"),
            HeaderName::from_static("x-hub-signature-256"),
            HeaderName::from_static("x-forgejo-signature"),
            HeaderName::from_static("x-gitea-signature"),
        ]);

    let api_router = build_api_router(state, cors);

    let resolved_static_dir = if let Some(dir) = static_dir {
        let p = PathBuf::from(dir);
        p.exists().then_some(p)
    } else {
        let candidate_rel = PathBuf::from("./web/build");
        let candidate_share = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|bin| bin.join("../share/revue/web")));
        let candidate_var = PathBuf::from("/var/lib/revue/web");

        if candidate_rel.exists() {
            Some(candidate_rel)
        } else if let Some(share) = candidate_share.filter(|p| p.exists()) {
            Some(share)
        } else if candidate_var.exists() {
            Some(candidate_var)
        } else {
            None
        }
    };

    let app = if let Some(static_path) = resolved_static_dir {
        info!("Serving SvelteKit web dashboard from {:?}", static_path);
        let fallback_page = static_path.join("200.html");
        let fallback_index = static_path.join("index.html");
        let fallback_file = if fallback_page.exists() {
            fallback_page
        } else {
            fallback_index
        };

        let serve_service = ServeDir::new(&static_path).fallback(ServeFile::new(fallback_file));

        Router::new()
            .merge(api_router)
            .fallback_service(serve_service)
            .layer(middleware::from_fn(add_cache_headers))
    } else {
        info!("No static dashboard directory found; serving API and status landing page");
        Router::new()
            .merge(api_router)
            .route(
                "/",
                get(|| async {
                    Html(
                        "<html><head><title>revue engine</title></head><body style='background:#0f172a;color:#f8fafc;font-family:sans-serif;padding:2rem;'><h1>revue code review engine</h1><p>Daemon running. Web dashboard build not located. API available at <code>/api/status</code>.</p></body></html>",
                    )
                }),
            )
            .layer(middleware::from_fn(add_cache_headers))
    };

    info!("revue daemon listening on http://{}", bind_addr);
    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, response::IntoResponse};
    use hmac::{KeyInit, Mac};

    fn compute_hmac(secret: &str, body: &[u8]) -> String {
        let mut mac = auth::HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    #[tokio::test]
    async fn a_configured_database_that_cannot_open_stops_the_daemon() {
        let dir = crate::providers::cli::EmptyDir::new("revue-db-test").unwrap();
        // The parent directory is missing, so even mode=rwc can't create the file.
        let url = format!(
            "sqlite://{}/missing/revue.db?mode=rwc",
            dir.path().display()
        );
        let Err(err) = open_database(Some(&url)).await else {
            panic!("an unopenable configured database must fail startup");
        };
        assert!(
            format!("{err:#}").contains("configured database"),
            "{err:#}"
        );

        let memory = open_database(Some("sqlite::memory:"))
            .await
            .unwrap()
            .unwrap();
        assert!(!memory.is_persistent().await);
        let file_url = format!("sqlite://{}/revue.db?mode=rwc", dir.path().display());
        let file = open_database(Some(&file_url)).await.unwrap().unwrap();
        assert!(file.is_persistent().await);
    }

    #[tokio::test]
    async fn status_reports_a_memory_only_daemon_as_degraded() {
        let state = Arc::new(ServerState::new(None, None, None, false, None));
        let res = get_status(State(state)).await.into_response();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "degraded");
        assert_eq!(json["database"], "memory");
    }

    #[tokio::test]
    async fn test_http_endpoints_auth_validation_and_feedback_hydration() {
        let db = crate::db::DbPool::connect("sqlite::memory:").await.unwrap();
        db.record_review(&crate::db::NewReviewRecord {
            repo: "owner/repo",
            pr_number: 7,
            title: "feat: add cache",
            author: "alice",
            status: "completed",
            provider_used: "Antigravity CLI",
            pass1: 3,
            pass2: 2,
            verified: 1,
            cost_saved: 0.0,
            duration_ms: 4200,
            summary: "Looks solid",
            findings_json: r#"[{"file":"src/lib.rs","line":10,"severity":"bug","title":"False alarm","comment":"Check bounds","confidence":9}]"#,
        })
        .await
        .unwrap();

        let state = ServerState::new(
            None,
            Some("wh-secret-99".to_string()),
            Some("api-key-99".to_string()),
            false,
            Some(db),
        );

        let app = build_api_router(Arc::new(state), CorsLayer::new())
            .layer(middleware::from_fn(add_cache_headers));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // 1. Public health & status
        let health = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(health.status(), 200);
        assert!(
            health
                .headers()
                .get("cache-control")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("no-store")
        );

        let status_json: serde_json::Value = client
            .get(format!("{base}/api/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        // The fixture's database is sqlite::memory:, which doesn't survive a restart.
        assert_eq!(status_json["status"], "degraded");
        assert_eq!(status_json["database"], "memory");
        assert_eq!(status_json["engine"], "revue");

        // 2. Protected GET routes require API key when configured
        for route in ["/api/reviews", "/api/feedback", "/api/skills"] {
            let unauth = client.get(format!("{base}{route}")).send().await.unwrap();
            assert_eq!(unauth.status(), 401, "{route} must reject missing API key");
        }

        // 3. Invalid trigger inputs rejected with 400
        for bad_trigger in [
            serde_json::json!({ "repo": "../evil", "pr": 1 }),
            serde_json::json!({ "repo": "owner/repo", "pr": 0 }),
        ] {
            let bad = client
                .post(format!("{base}/api/trigger"))
                .header("x-revue-key", "api-key-99")
                .json(&bad_trigger)
                .send()
                .await
                .unwrap();
            assert_eq!(bad.status(), 400);
        }

        // 4. Webhook signature & payload checks
        let unsigned = client
            .post(format!("{base}/webhook"))
            .body(r#"{"action":"closed"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(unsigned.status(), 401);

        let body =
            br#"{"action":"closed","pull_request":{"number":1},"repository":{"full_name":"a/b"}}"#;
        let sig = compute_hmac("wh-secret-99", body);
        let signed = client
            .post(format!("{base}/webhook"))
            .header("x-github-event", "pull_request")
            .header("x-hub-signature-256", format!("sha256={sig}"))
            .body(body.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(signed.status(), 200);

        let bad_body = b"{not-json";
        let bad_sig = compute_hmac("wh-secret-99", bad_body);
        let malformed = client
            .post(format!("{base}/webhook"))
            .header("x-github-event", "pull_request")
            .header("x-hub-signature-256", format!("sha256={bad_sig}"))
            .body(bad_body.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(malformed.status(), 400);

        // 5. Feedback CRUD + hydration into GET /api/reviews
        let no_key = client
            .post(format!("{base}/api/feedback"))
            .json(&serde_json::json!({
                "repo": "owner/repo",
                "file_path": "src/lib.rs",
                "issue_title": "False alarm",
                "feedback_type": "false_positive"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(no_key.status(), 401);

        let created = client
            .post(format!("{base}/api/feedback"))
            .header("x-revue-key", "api-key-99")
            .json(&serde_json::json!({
                "repo": "owner/repo",
                "file_path": "src/lib.rs",
                "issue_title": "False alarm",
                "feedback_type": "false_positive",
                "reason": "Handled upstream"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), 200);

        let reviews_resp: serde_json::Value = client
            .get(format!("{base}/api/reviews"))
            .header("x-revue-key", "api-key-99")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            reviews_resp[0]["findings"][0]["feedback"], "false_positive",
            "DB review findings must hydrate dismissed feedback state"
        );

        let list_resp: serde_json::Value = client
            .get(format!("{base}/api/feedback"))
            .header("x-revue-key", "api-key-99")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let list = list_resp["feedback"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        let id = list[0]["id"].as_i64().unwrap();

        let deleted = client
            .post(format!("{base}/api/feedback/delete"))
            .header("authorization", "Bearer api-key-99")
            .json(&serde_json::json!({ "id": id }))
            .send()
            .await
            .unwrap();
        assert_eq!(deleted.status(), 200);

        let list_after_resp: serde_json::Value = client
            .get(format!("{base}/api/feedback"))
            .header("x-revue-key", "api-key-99")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(list_after_resp["feedback"].as_array().unwrap().is_empty());

        server_task.abort();
    }

    #[test]
    fn resolve_bind_addr_prefers_cli_then_config_then_default() {
        assert_eq!(
            resolve_bind_addr(Some("0.0.0.0:9000"), "127.0.0.1:8080"),
            "0.0.0.0:9000"
        );
        assert_eq!(resolve_bind_addr(None, "0.0.0.0:9000"), "0.0.0.0:9000");
        assert_eq!(resolve_bind_addr(None, "   "), "127.0.0.1:8383");
    }

    #[tokio::test]
    async fn daemon_startup_fails_when_selected_config_cannot_load() {
        let err = run_daemon(
            None,
            Some("/nonexistent/revue-missing-config.yaml"),
            None,
            None,
            Some("sqlite::memory:"),
            None,
            false,
        )
        .await
        .expect_err("missing explicit config must abort daemon startup");
        assert!(
            format!("{err:#}").contains("/nonexistent/revue-missing-config.yaml"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn get_reviews_keeps_unpersisted_terminal_reviews_alongside_db_history() {
        let db = crate::db::DbPool::connect("sqlite::memory:").await.unwrap();
        db.record_review(&crate::db::NewReviewRecord {
            repo: "owner/repo",
            pr_number: 1,
            title: "older persisted review",
            author: "alice",
            status: "completed",
            provider_used: "mock",
            pass1: 1,
            pass2: 0,
            verified: 1,
            cost_saved: 0.0,
            duration_ms: 1000,
            summary: "From DB",
            findings_json: "[]",
        })
        .await
        .unwrap();

        let state = Arc::new(ServerState::new(None, None, None, false, Some(db)));
        {
            let mut reviews = state.reviews.write().await;
            reviews.push(ReviewRecord {
                id: "in-mem-unpersisted".to_string(),
                repo: "owner/repo".to_string(),
                pr_number: 2,
                title: Some("unpersisted review".to_string()),
                status: "completed".to_string(),
                pass1_candidates: 2,
                pass2_verified: 1,
                duration_secs: 2,
                provider_used: "mock".to_string(),
                created_at: crate::db::now_rfc3339(),
                summary: "DB insert failed".to_string(),
                forge: "github".to_string(),
                findings: Vec::new(),
                persisted: false,
            });
            reviews.push(ReviewRecord {
                id: "in-mem-persisted".to_string(),
                repo: "owner/repo".to_string(),
                pr_number: 1,
                title: Some("duplicate persisted".to_string()),
                status: "completed".to_string(),
                pass1_candidates: 1,
                pass2_verified: 1,
                duration_secs: 1,
                provider_used: "mock".to_string(),
                created_at: crate::db::now_rfc3339(),
                summary: "Already in DB".to_string(),
                forge: "github".to_string(),
                findings: Vec::new(),
                persisted: true,
            });
        }

        let res = get_reviews(
            State(state),
            axum::http::HeaderMap::new(),
            axum::extract::ConnectInfo("127.0.0.1:12345".parse().unwrap()),
        )
        .await;
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let list: Vec<ReviewRecord> = serde_json::from_slice(&body).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "in-mem-unpersisted");
        assert_eq!(list[1].pr_number, 1);
    }

    #[tokio::test]
    async fn memory_mode_feedback_can_be_recorded_listed_and_deleted() {
        let state = Arc::new(ServerState::new(None, None, None, false, None));
        {
            let mut reviews = state.reviews.write().await;
            reviews.push(ReviewRecord {
                id: "mem-1".to_string(),
                repo: "owner/repo".to_string(),
                pr_number: 5,
                title: Some("test".to_string()),
                status: "completed".to_string(),
                pass1_candidates: 1,
                pass2_verified: 1,
                duration_secs: 1,
                provider_used: "mock".to_string(),
                created_at: crate::db::now_rfc3339(),
                summary: "test".to_string(),
                forge: "github".to_string(),
                findings: vec![Finding {
                    file: "src/lib.rs".to_string(),
                    line: 10,
                    severity: "warning".to_string(),
                    title: "False alarm".to_string(),
                    body: "test".to_string(),
                    snippet: None,
                    confidence: Some(9),
                    feedback: None,
                }],
                persisted: false,
            });
        }
        let addr = axum::extract::ConnectInfo("127.0.0.1:12345".parse().unwrap());
        let create = record_finding_feedback(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            addr,
            axum::Json(FeedbackRequest {
                review_id: Some("mem-1".to_string()),
                repo: "owner/repo".to_string(),
                file_path: "src/lib.rs".to_string(),
                issue_title: "False alarm".to_string(),
                feedback_type: "false_positive".to_string(),
                reason: Some("Intentional".to_string()),
            }),
        )
        .await;
        assert_eq!(create.status(), axum::http::StatusCode::OK);
        assert_eq!(
            state.reviews.read().await[0].findings[0]
                .feedback
                .as_deref(),
            Some("false_positive")
        );

        let list_res =
            get_all_feedback(State(state.clone()), axum::http::HeaderMap::new(), addr).await;
        let list_body = axum::body::to_bytes(list_res.into_body(), usize::MAX)
            .await
            .unwrap();
        let list_json: serde_json::Value = serde_json::from_slice(&list_body).unwrap();
        let entries = list_json["feedback"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        let id = entries[0]["id"].as_i64().unwrap();

        let del = delete_feedback_entry(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            addr,
            axum::Json(DeleteFeedbackRequest { id }),
        )
        .await;
        assert_eq!(del.status(), axum::http::StatusCode::OK);
        assert_eq!(state.reviews.read().await[0].findings[0].feedback, None);

        let del_missing = delete_feedback_entry(
            State(state),
            axum::http::HeaderMap::new(),
            addr,
            axum::Json(DeleteFeedbackRequest { id }),
        )
        .await;
        assert_eq!(del_missing.status(), axum::http::StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn synthesize_rule_rejects_broken_config_instead_of_falling_back() {
        let state = Arc::new(ServerState::new(
            Some("/nonexistent/broken-revue.yaml".to_string()),
            None,
            None,
            false,
            None,
        ));
        let res = handle_synthesize_rule(
            State(state),
            axum::http::HeaderMap::new(),
            axum::extract::ConnectInfo("127.0.0.1:12345".parse().unwrap()),
            axum::Json(crate::synthesizer::RuleSynthesizeRequest {
                repo: "owner/repo".to_string(),
                file: "src/lib.rs".to_string(),
                line: Some(1),
                title: "Test".to_string(),
                comment: "Test".to_string(),
                snippet: None,
                commit: false,
            }),
        )
        .await;
        assert_eq!(res.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }
}
