//! Shared HTTP DTOs and daemon state for the Revue Axum server.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64};
use std::time::Instant;
use tokio::sync::{Mutex, RwLock, Semaphore};

pub(crate) const MAX_CONCURRENT_REVIEWS: usize = 4;
pub(crate) const MAX_IN_MEMORY_REVIEWS: usize = 100;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Finding {
    pub file: String,
    pub line: u64,
    pub severity: String,
    pub title: String,
    #[serde(alias = "comment")]
    pub body: String,
    #[serde(default, alias = "suggestion")]
    pub snippet: Option<String>,
    pub confidence: Option<u8>,
    #[serde(default)]
    pub feedback: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ReviewRecord {
    pub id: String,
    pub repo: String,
    pub pr_number: u64,
    pub title: Option<String>,
    pub status: String,
    pub pass1_candidates: u32,
    pub pass2_verified: u32,
    pub duration_secs: u64,
    pub provider_used: String,
    pub created_at: String,
    pub summary: String,
    pub forge: String,
    pub findings: Vec<Finding>,
    #[serde(skip)]
    pub persisted: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DaemonMetrics {
    pub total_reviews: u64,
    pub pass1_candidates: u64,
    pub pass2_filtered: u64,
    pub verified_findings: u64,
    pub avg_cost_saved: String,
    pub uptime: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ProviderStatus {
    pub name: String,
    pub r#type: String,
    pub model: String,
    pub status: String,
    pub cost_per_token: String,
    pub latency_avg: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DaemonStatusResponse {
    pub status: String,
    pub version: String,
    pub engine: String,
    pub uptime_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forge_url: Option<String>,
    pub metrics: DaemonMetrics,
    pub providers: Vec<ProviderStatus>,
    /// `persistent`, or `memory` when the database could not be opened.
    pub database: String,
}

#[derive(Deserialize, Debug)]
pub struct TriggerRequest {
    pub repo: String,
    #[serde(alias = "number")]
    pub pr: u64,
    #[serde(default)]
    pub publish: Option<bool>,
}

#[derive(Deserialize, Debug)]
pub struct FeedbackRequest {
    pub review_id: Option<String>,
    pub repo: String,
    pub file_path: String,
    pub issue_title: String,
    pub feedback_type: String,
    pub reason: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct DeleteFeedbackRequest {
    pub id: i64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PendingFollowUp {
    pub rerun: bool,
    pub publish: bool,
    pub source: &'static str,
}

#[derive(Clone)]
pub struct ServerState {
    pub config_path: Option<String>,
    pub webhook_secret: Option<String>,
    pub api_key: Option<String>,
    pub insecure_webhooks: bool,
    pub start_time: Instant,
    pub db: Option<crate::db::DbPool>,
    pub reviews: Arc<RwLock<Vec<ReviewRecord>>>,
    pub feedback: Arc<RwLock<Vec<crate::db::FindingFeedback>>>,
    pub feedback_seq: Arc<AtomicI64>,
    pub manual_review_seq: Arc<AtomicU64>,
    pub review_semaphore: Arc<Semaphore>,
    pub in_flight_reviews: Arc<Mutex<HashMap<(String, u64), PendingFollowUp>>>,
}

impl ServerState {
    pub fn new(
        config_path: Option<String>,
        webhook_secret: Option<String>,
        api_key: Option<String>,
        insecure_webhooks: bool,
        db: Option<crate::db::DbPool>,
    ) -> Self {
        Self {
            config_path,
            webhook_secret,
            api_key,
            insecure_webhooks,
            start_time: Instant::now(),
            db,
            reviews: Arc::new(RwLock::new(Vec::new())),
            feedback: Arc::new(RwLock::new(Vec::new())),
            // Seed from wall-clock milliseconds so memory-mode handles do not collide across restarts.
            feedback_seq: Arc::new(AtomicI64::new(
                jiff::Timestamp::now().as_millisecond().max(1),
            )),
            manual_review_seq: Arc::new(AtomicU64::new(1)),
            review_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_REVIEWS)),
            in_flight_reviews: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_finding_deserialization_round_trip() {
        let serialized_issues = r#"[
            {
                "file": "src/main.rs",
                "line": 42,
                "severity": "warning",
                "title": "Unchecked error return",
                "comment": "File write result is discarded",
                "suggestion": "std::fs::write(path, data)?;"
            }
        ]"#;

        let findings: Vec<Finding> = serde_json::from_str(serialized_issues).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].body, "File write result is discarded");
        assert_eq!(
            findings[0].snippet.as_deref(),
            Some("std::fs::write(path, data)?;")
        );
    }
}
