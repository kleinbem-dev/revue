//! Bounded, deduplicated background review job execution and in-memory history capping.

use super::types::{Finding, MAX_IN_MEMORY_REVIEWS, PendingFollowUp, ReviewRecord, ServerState};
use crate::config::RevueConfig;
use crate::reviewer::{is_forgejo_target, run_pr_review_with_feedback};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

struct InFlightGuard {
    map: Arc<Mutex<HashMap<(String, u64), PendingFollowUp>>>,
    key: Option<(String, u64)>,
}

impl InFlightGuard {
    fn disarm(&mut self) {
        self.key = None;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        if let Ok(mut guard) = self.map.try_lock() {
            guard.remove(&key);
        } else {
            let map = self.map.clone();
            tokio::spawn(async move {
                map.lock().await.remove(&key);
            });
        }
    }
}

pub(crate) fn cap_terminal_reviews(reviews: &mut Vec<ReviewRecord>, max_terminal: usize) {
    let mut terminal_seen = 0usize;
    reviews.retain(|r| {
        if r.status == "running" {
            true
        } else {
            terminal_seen += 1;
            terminal_seen <= max_terminal
        }
    });
}

/// Enqueues a bounded, deduplicated background review task for `(repo, pr)`.
/// If `(repo, pr)` is already running, records a follow-up pass (coalescing `publish`) and returns `false`.
pub(crate) async fn spawn_review_job(
    state: Arc<ServerState>,
    repo: String,
    pr: u64,
    publish: bool,
    source: &'static str,
) -> bool {
    let key = (repo.clone(), pr);
    {
        let mut active = state.in_flight_reviews.lock().await;
        if let Some(pending) = active.get_mut(&key) {
            pending.rerun = true;
            pending.publish |= publish;
            pending.source = source;
            info!(
                "Coalescing follow-up {} review request for {} #{} (publish: {})",
                source, repo, pr, pending.publish
            );
            return false;
        }
        active.insert(key.clone(), PendingFollowUp::default());
    }
    let mut guard = InFlightGuard {
        map: state.in_flight_reviews.clone(),
        key: Some(key.clone()),
    };

    tokio::spawn(async move {
        let mut cur_publish = publish;
        let mut cur_source = source;

        loop {
            let cfg = RevueConfig::find_and_load(state.config_path.as_deref()).unwrap_or_default();
            let provider_hint = if cfg.providers.cascade.is_empty() {
                "Cascade".to_string()
            } else {
                format!("Cascade ({})", cfg.providers.cascade.join(" → "))
            };
            let forge_kind = if is_forgejo_target(&cfg, &repo) {
                "forgejo".to_string()
            } else {
                "github".to_string()
            };

            let seq = state.manual_review_seq.fetch_add(1, Ordering::Relaxed);
            let clean_repo = repo.replace('/', "-");
            let review_id = format!("rev-{}-{}-{}-{}", cur_source, clean_repo, pr, seq);
            let pending_review = ReviewRecord {
                id: review_id.clone(),
                repo: repo.clone(),
                pr_number: pr,
                title: Some(format!("PR #{}: Inspecting pull request changes", pr)),
                status: "running".to_string(),
                pass1_candidates: 0,
                pass2_verified: 0,
                duration_secs: 0,
                provider_used: provider_hint,
                created_at: crate::db::now_rfc3339(),
                summary: if cur_publish {
                    "Two-pass review executing (live publishing enabled).".to_string()
                } else {
                    "Two-pass review executing (dry-run preview).".to_string()
                },
                forge: forge_kind,
                findings: Vec::new(),
                persisted: false,
            };

            {
                let mut reviews = state.reviews.write().await;
                reviews.retain(|r| !(r.pr_number == pr && r.repo == repo && r.status == "running"));
                reviews.insert(0, pending_review);
                cap_terminal_reviews(&mut reviews, MAX_IN_MEMORY_REVIEWS);
            }

            let result = {
                let _permit = state.review_semaphore.clone().acquire_owned().await.ok();
                let in_memory_fps = if state.db.is_none() {
                    let fb = state.feedback.read().await;
                    fb.iter()
                        .filter(|f| f.repo == repo && f.feedback_type == "false_positive")
                        .take(20)
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                let start = Instant::now();
                let res = run_pr_review_with_feedback(
                    pr,
                    Some(&repo),
                    !cur_publish,
                    state.config_path.as_deref(),
                    state.db.as_ref(),
                    &in_memory_fps,
                )
                .await;
                (res, start.elapsed().as_millis() as u64)
            };

            match result {
                (Ok(res), _) => {
                    let mut reviews = state.reviews.write().await;
                    if let Some(r) = reviews.iter_mut().find(|r| r.id == review_id) {
                        r.status = "completed".to_string();
                        r.duration_secs = (res.duration_ms / 1000).max(1);
                        r.pass1_candidates = res.pass1_candidates as u32;
                        r.pass2_verified = res.pass2_verified as u32;
                        r.provider_used = res.provider_used;
                        r.title = Some(format!("PR #{}: Review analysis completed", pr));
                        r.summary = res.summary;
                        r.persisted = res.db_persisted;
                        r.findings = res
                            .issues
                            .iter()
                            .map(|issue| Finding {
                                file: issue.file.clone(),
                                line: issue.line,
                                severity: issue.severity.clone(),
                                title: issue.title.clone(),
                                body: issue.comment.clone(),
                                snippet: issue.suggestion.clone(),
                                confidence: issue.confidence,
                                feedback: None,
                            })
                            .collect();
                    }
                    cap_terminal_reviews(&mut reviews, MAX_IN_MEMORY_REVIEWS);
                    info!(
                        "{} review completed for {} #{} (published: {}, findings: {})",
                        cur_source,
                        repo,
                        pr,
                        cur_publish,
                        res.issues.len()
                    );
                }
                (Err(e), duration_ms) => {
                    let fail_title = format!("PR #{}: Review failed", pr);
                    let fail_summary = format!("Review pipeline failed: {}", e);
                    error!("{} review failed for {} #{}: {:?}", cur_source, repo, pr, e);
                    let persisted = if let Some(db) = &state.db {
                        let rec = crate::db::NewReviewRecord {
                            repo: &repo,
                            pr_number: pr as i64,
                            title: &fail_title,
                            author: "unknown",
                            status: "failed",
                            provider_used: "error",
                            pass1: 0,
                            pass2: 0,
                            verified: 0,
                            cost_saved: 0.0,
                            duration_ms: duration_ms as i64,
                            summary: &fail_summary,
                            findings_json: "[]",
                        };
                        db.record_review(&rec).await.is_ok()
                    } else {
                        false
                    };
                    // A published review that never ran must not look like a clean one.
                    if cur_publish
                        && e.downcast_ref::<crate::providers::AllProvidersFailed>()
                            .is_some()
                        && let Err(post_err) = crate::reviewer::post_review_unavailable_notice(
                            pr,
                            &repo,
                            state.config_path.as_deref(),
                        )
                        .await
                    {
                        warn!(
                            "Could not post the review-unavailable notice on {} #{}: {}",
                            repo, pr, post_err
                        );
                    }
                    let mut reviews = state.reviews.write().await;
                    if let Some(r) = reviews.iter_mut().find(|r| r.id == review_id) {
                        r.status = "failed".to_string();
                        r.duration_secs = (duration_ms / 1000).max(1);
                        r.title = Some(fail_title);
                        r.summary = fail_summary;
                        r.persisted = persisted;
                    }
                    cap_terminal_reviews(&mut reviews, MAX_IN_MEMORY_REVIEWS);
                }
            }

            let mut active = state.in_flight_reviews.lock().await;
            if let Some(pending) = active.get_mut(&key)
                && pending.rerun
            {
                cur_publish = pending.publish;
                cur_source = if pending.source.is_empty() {
                    cur_source
                } else {
                    pending.source
                };
                *pending = PendingFollowUp::default();
                continue;
            }
            active.remove(&key);
            guard.disarm();
            break;
        }
    });

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cap_terminal_reviews_retains_running_records() {
        let mk = |id: &str, status: &str| ReviewRecord {
            id: id.to_string(),
            repo: "owner/repo".to_string(),
            pr_number: 1,
            title: None,
            status: status.to_string(),
            pass1_candidates: 0,
            pass2_verified: 0,
            duration_secs: 0,
            provider_used: "mock".to_string(),
            created_at: String::new(),
            summary: String::new(),
            forge: "github".to_string(),
            findings: Vec::new(),
            persisted: false,
        };
        let mut reviews = vec![
            mk("t1", "completed"),
            mk("t2", "failed"),
            mk("t3", "completed"),
            mk("run-oldest", "running"),
        ];
        cap_terminal_reviews(&mut reviews, 2);
        let ids: Vec<&str> = reviews.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["t1", "t2", "run-oldest"]);
    }
}
