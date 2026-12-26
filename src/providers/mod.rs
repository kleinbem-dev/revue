use anyhow::Result;
use async_trait::async_trait;
use std::collections::HashSet;
use std::sync::Mutex;
use tracing::{info, warn};

pub mod antigravity;
pub mod claude;
pub mod cli;
pub mod gemini;
pub mod openai_compat;

#[async_trait]
pub trait Provider: Send + Sync {
    /// Human-readable name of the provider
    fn name(&self) -> &str;

    /// Execute a review prompt and return the raw LLM text response
    async fn complete(&self, prompt: &str) -> Result<String>;

    /// Optional best-effort post-review VRAM handoff hook (e.g. `POST /v1/unload`
    /// on Mesh-LLM / LayerStream so GPU memory is immediately reclaimed for other workloads).
    async fn release_vram(&self) {}
}

/// No provider in the cascade produced a usable answer; holds one line per attempt.
#[derive(Debug)]
pub struct AllProvidersFailed(pub Vec<String>);

impl std::fmt::Display for AllProvidersFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "All providers in the fallback chain failed:\n{}",
            self.0.join("\n")
        )
    }
}

impl std::error::Error for AllProvidersFailed {}

pub struct ProviderChain {
    providers: Vec<Box<dyn Provider>>,
    /// Providers whose call failed. A chain lives for one review, so later passes
    /// try these last instead of repeating a quota or connection error first.
    failed: Mutex<HashSet<usize>>,
}

impl ProviderChain {
    pub fn new(providers: Vec<Box<dyn Provider>>) -> Self {
        Self {
            providers,
            failed: Mutex::new(HashSet::new()),
        }
    }

    /// Cascade order for the next call: providers that have not failed, then the failed ones.
    fn attempt_order(&self) -> Vec<usize> {
        let failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        let (demoted, healthy): (Vec<usize>, Vec<usize>) =
            (0..self.providers.len()).partition(|i| failed.contains(i));
        healthy.into_iter().chain(demoted).collect()
    }

    /// Try providers in sequence. If one fails, automatically fall back to the next provider in the chain.
    pub async fn complete_with_fallback(&self, prompt: &str) -> Result<(String, String)> {
        self.complete_and_parse_with_fallback(prompt, |resp| Ok(resp.to_string()))
            .await
    }

    /// Try providers in sequence, parsing each response and failing over when completion or parsing fails.
    pub async fn complete_and_parse_with_fallback<T, F>(
        &self,
        prompt: &str,
        mut parse: F,
    ) -> Result<(T, String)>
    where
        F: FnMut(&str) -> Result<T>,
    {
        if self.providers.is_empty() {
            return Err(AllProvidersFailed(vec![
                "No LLM providers configured in fallback chain".to_string(),
            ])
            .into());
        }

        let mut errors = Vec::new();

        for idx in self.attempt_order() {
            let provider = &self.providers[idx];
            info!("Attempting review with provider: {}", provider.name());
            match provider.complete(prompt).await {
                Ok(response) => match parse(&response) {
                    Ok(parsed) => {
                        info!("Successfully generated review using {}", provider.name());
                        return Ok((parsed, provider.name().to_string()));
                    }
                    Err(err) => {
                        warn!(
                            "Provider '{}' returned unparseable output: {}. Failing over...",
                            provider.name(),
                            err
                        );
                        errors.push(format!("{}: {}", provider.name(), err));
                    }
                },
                Err(err) => {
                    warn!(
                        "Provider '{}' failed or hit limits: {}. Failing over...",
                        provider.name(),
                        err
                    );
                    self.failed
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(idx);
                    errors.push(format!("{}: {}", provider.name(), err));
                }
            }
        }

        Err(AllProvidersFailed(errors).into())
    }

    /// Invokes best-effort VRAM handoff hooks on every provider in the chain.
    /// Providers that were not called (or have no unload hook configured) are no-ops.
    pub async fn release_vram(&self) {
        for provider in &self.providers {
            provider.release_vram().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Fails while `up` is false and counts every call.
    struct FlakyProvider {
        name: &'static str,
        up: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Provider for FlakyProvider {
        fn name(&self) -> &str {
            self.name
        }

        async fn complete(&self, _prompt: &str) -> Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.up.load(Ordering::SeqCst) {
                Ok(self.name.to_string())
            } else {
                Err(anyhow!("quota exhausted"))
            }
        }
    }

    fn flaky(name: &'static str, up: bool) -> (FlakyProvider, Arc<AtomicBool>, Arc<AtomicUsize>) {
        let up = Arc::new(AtomicBool::new(up));
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = FlakyProvider {
            name,
            up: up.clone(),
            calls: calls.clone(),
        };
        (provider, up, calls)
    }

    #[tokio::test]
    async fn later_passes_do_not_repeat_a_failed_provider_first() {
        let (first, _, first_calls) = flaky("first", false);
        let (second, _, second_calls) = flaky("second", true);
        let chain = ProviderChain::new(vec![Box::new(first), Box::new(second)]);

        for _ in 0..2 {
            let (_, used) = chain.complete_with_fallback("prompt").await.unwrap();
            assert_eq!(used, "second");
        }
        assert_eq!(first_calls.load(Ordering::SeqCst), 1);
        assert_eq!(second_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_failed_provider_stays_the_last_resort() {
        let (first, first_up, first_calls) = flaky("first", false);
        let (second, second_up, _) = flaky("second", true);
        let chain = ProviderChain::new(vec![Box::new(first), Box::new(second)]);

        chain.complete_with_fallback("prompt").await.unwrap();
        first_up.store(true, Ordering::SeqCst);
        second_up.store(false, Ordering::SeqCst);

        let (_, used) = chain.complete_with_fallback("prompt").await.unwrap();
        assert_eq!(used, "first");
        assert_eq!(first_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn exhausted_cascade_is_a_typed_error_listing_each_attempt() {
        let (first, _, _) = flaky("first", false);
        let (second, _, _) = flaky("second", false);
        let chain = ProviderChain::new(vec![Box::new(first), Box::new(second)]);

        let err = chain.complete_with_fallback("prompt").await.unwrap_err();
        let failed = err
            .downcast_ref::<AllProvidersFailed>()
            .expect("typed error");
        assert_eq!(failed.0.len(), 2);
        assert!(err.to_string().contains("first: quota exhausted"));

        // Callers may add context on the way up; the server still has to recognise it.
        let wrapped = err.context("pass 1").context("review failed");
        assert!(wrapped.downcast_ref::<AllProvidersFailed>().is_some());
    }

    #[tokio::test]
    async fn empty_provider_chain_returns_all_providers_failed() {
        let chain = ProviderChain::new(Vec::new());
        let err = chain.complete_with_fallback("prompt").await.unwrap_err();
        assert!(
            err.downcast_ref::<AllProvidersFailed>().is_some(),
            "empty chain must be typed as AllProvidersFailed: {err:#}"
        );
        assert!(
            err.to_string()
                .contains("No LLM providers configured in fallback chain")
        );
    }

    #[tokio::test]
    async fn unparseable_output_does_not_demote_a_provider() {
        let chain = ProviderChain::new(vec![
            Box::new(StubProvider {
                name: "chatty",
                output: "not json",
            }),
            Box::new(StubProvider {
                name: "healthy",
                output: "{}",
            }),
        ]);
        chain
            .complete_and_parse_with_fallback("prompt", |s| {
                serde_json::from_str::<serde_json::Value>(s).map_err(Into::into)
            })
            .await
            .unwrap();
        assert_eq!(chain.attempt_order(), vec![0, 1]);
    }

    struct StubProvider {
        name: &'static str,
        output: &'static str,
    }

    #[async_trait]
    impl Provider for StubProvider {
        fn name(&self) -> &str {
            self.name
        }

        async fn complete(&self, _prompt: &str) -> Result<String> {
            Ok(self.output.to_string())
        }
    }

    #[tokio::test]
    async fn cascades_when_first_provider_returns_unparseable_output() {
        let chain = ProviderChain::new(vec![
            Box::new(StubProvider {
                name: "broken",
                output: "```json\n{\"summary\":\"truncated",
            }),
            Box::new(StubProvider {
                name: "healthy",
                output: "{\"ok\":true}",
            }),
        ]);
        let (val, used) = chain
            .complete_and_parse_with_fallback("prompt", |s| {
                serde_json::from_str::<serde_json::Value>(s).map_err(Into::into)
            })
            .await
            .expect("second provider should succeed");
        assert_eq!(used, "healthy");
        assert_eq!(val["ok"], true);
    }
}
