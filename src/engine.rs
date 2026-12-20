//! Binary-side orchestration layer for lok.
//!
//! This module wraps the `lokomotiv` backend library with lok-specific
//! orchestration: config-driven backend selection, timeout resolution against
//! the orchestration `Config`, retry policies derived from `Defaults`, and
//! progress reporting for CLI queries.

pub use lokomotiv::backend::*;

use crate::config::{BackendConfig, Config, Defaults};
use anyhow::Result;
use colored::Colorize;
use futures::future::join_all;
use indicatif::{ProgressBar, ProgressStyle};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn create_claude_backend(config: &Config) -> Result<ClaudeBackend> {
    let backend_config = config
        .backends
        .get("claude")
        .ok_or_else(|| anyhow::anyhow!("Claude backend not configured"))?;
    ClaudeBackend::new(backend_config)
}

pub struct QueryResult {
    pub backend: String,
    pub output: String,
    pub success: bool,
    pub elapsed_ms: u64,
    pub error: Option<BackendError>,
}

pub fn get_retry_policy(config: &BackendConfig, defaults: &Defaults) -> RetryPolicy {
    RetryPolicy::from_backend_config(
        config,
        RetryDefaults {
            max_retries: defaults.max_retries,
            retry_delay_ms: defaults.retry_delay_ms,
        },
    )
}

pub fn effective_timeout(
    step_timeout: Option<Duration>,
    backend_name: &str,
    config: &Config,
) -> Duration {
    resolve_timeout(
        step_timeout,
        config.backends.get(backend_name).and_then(|b| b.timeout),
        config.defaults.timeout,
    )
}

pub fn step_context_for_backend<'a>(
    prompt: &'a str,
    cwd: &'a Path,
    config: &'a Config,
    backend_name: &str,
) -> StepContext<'a> {
    let timeout = Some(effective_timeout(None, backend_name, config));
    let model = config
        .backends
        .get(backend_name)
        .and_then(|backend| backend.model.as_deref());

    StepContext {
        timeout,
        ..StepContext::from_prompt(prompt, cwd, model)
    }
}

pub struct Engine;

impl Engine {
    /// Warm up all enabled backends in parallel, populating the health cache.
    pub async fn warmup_backends(config: &Config) -> Result<()> {
        HEALTH_TTL_LOGGED.get_or_init(|| {
            eprintln!(
                "info: Health cache TTL: {}",
                humantime::format_duration(health_cache_ttl())
            );
        });
        let mut futures = Vec::with_capacity(config.backends.len());

        for (name, backend_config) in &config.backends {
            if !backend_config.enabled {
                continue;
            }

            let retry_policy = get_retry_policy(backend_config, &config.defaults);
            // One key for the skip-check, the construction and the write-back.
            // Deriving the write-back key separately - from `backend.name()`, as
            // this once did - was harmless while the cache was keyed by name and
            // becomes a silent bug now: the probe would land under a different
            // key than the one read, so `is_available` would never see it.
            let key = BackendKey::new(name, backend_config, &retry_policy);

            // Skip only if this backend has already been probed and the entry is still fresh.
            // Entries inserted by create_backend (e.g. via display_backends_status or
            // get_backends) have health = None and still need a real probe here.
            {
                let cache = get_backend_cache();
                let lock = cache.read().expect("backend cache lock poisoned");
                let ttl = health_cache_ttl();
                if let Some(entry) = lock.get(&key) {
                    if entry.health.is_some() && is_cache_entry_fresh(entry, ttl) {
                        continue;
                    }
                }
            } // lock dropped before cross-backend work

            match create_backend(name, backend_config, retry_policy) {
                Ok(backend) => {
                    futures.push(async move {
                        let res = backend.health_check().await;
                        (key, Arc::clone(&backend), res)
                    });
                }
                Err(e) => {
                    eprintln!(
                        "{} Failed to construct backend {}: {}",
                        "warning:".yellow(),
                        name,
                        e
                    );
                }
            }
        }

        if futures.is_empty() {
            return Ok(());
        }

        let results = futures::future::join_all(futures).await;

        // Process results outside the write lock to minimize lock hold time
        // (eprintln! can block on I/O, so it runs before the lock)
        let mut updates: Vec<(BackendKey, Arc<dyn Backend>, HealthStatus)> =
            Vec::with_capacity(results.len());
        for (key, backend, res) in results {
            match res {
                Ok(status) => {
                    updates.push((key, backend, status));
                }
                Err(e) => {
                    eprintln!(
                        "{} Health check failed for backend {}: {}",
                        "warning:".yellow(),
                        key.name(),
                        e
                    );
                    updates.push((key, backend, HealthStatus::new_unavailable()));
                }
            }
        }

        // Update unified cache. Use insert() (not get_mut()) so the writeback is
        // idempotent: if another caller clears the cache between create_backend and
        // here, the probed result still lands instead of being silently dropped.
        //
        // Unconditional insert is correct here where it would be wrong in
        // create_backend: this writes a completed probe, so overwriting an
        // entry improves it rather than erasing it.
        let cache = get_backend_cache();
        let mut lock = cache.write().expect("backend cache lock poisoned");
        let now = Instant::now();
        for (key, backend, status) in updates {
            lock.insert(
                key,
                CachedBackend {
                    backend,
                    health: Some(status),
                    checked_at: Some(now),
                },
            );
        }

        Ok(())
    }

    /// Check if a backend is available in the cache.
    /// Returns `false` immediately if the cache hasn't been initialized yet,
    /// avoiding unnecessary RwLock+HashMap allocation.
    #[cfg(test)]
    pub fn is_backend_available(key: &BackendKey) -> bool {
        let Some(cache) = BACKEND_CACHE.get() else {
            return false;
        };
        let ttl = health_cache_ttl();
        let lock = cache.read().expect("backend cache lock poisoned");
        let Some(entry) = lock.get(key) else {
            return false;
        };
        if !is_cache_entry_fresh(entry, ttl) {
            return false;
        }
        entry.health.as_ref().map(|h| h.available).unwrap_or(false)
    }
}

/// Return the cached health status for a backend if it exists and is fresh.
pub fn get_cached_health(key: &BackendKey) -> Option<HealthStatus> {
    let cache = BACKEND_CACHE.get()?;
    let ttl = health_cache_ttl();
    let lock = cache.read().expect("backend cache lock poisoned");
    let entry = lock.get(key)?;
    if !is_cache_entry_fresh(entry, ttl) {
        return None;
    }
    entry.health.clone()
}

/// Cached health for `name`, but only when exactly one configuration of it is
/// cached.
///
/// Returns `None` when nothing matches and, deliberately, also when more than
/// one configuration of that name is present. Callers hold only a name - no
/// `BackendConfig` is in scope - so with several configurations cached there is
/// no honest way to say which one the caller meant, and `HashMap` iteration
/// order is not an answer.
///
/// Treat `None` as "cannot answer" and skip the cache-based check. That matters
/// most on the Ollama model-validation path in `workflow.rs`, which turns this
/// into a hard `WorkflowError::UnknownModel` that rejects the user's workflow:
/// guessing there could reject a model that is present on the endpoint the step
/// will actually use, or accept one that is absent from it.
///
/// Never use this to select an instance. Use the [`BackendKey`] the caller
/// passed to [`create_backend`].
pub fn unambiguous_cached_health(name: &str) -> Option<HealthStatus> {
    let cache = BACKEND_CACHE.get()?;
    let ttl = health_cache_ttl();
    let lock = cache.read().expect("backend cache lock poisoned");

    let mut matches = lock.iter().filter(|(key, _)| key.name() == name);
    let (_, entry) = matches.next()?;
    if matches.next().is_some() {
        return None; // ambiguous: refuse rather than pick
    }
    if !is_cache_entry_fresh(entry, ttl) {
        return None;
    }
    entry.health.clone()
}

pub fn get_backends(config: &Config, filter: Option<&str>) -> Result<Vec<Arc<dyn Backend>>> {
    let mut backends = Vec::new();

    let filter_names: Option<Vec<&str>> = filter.map(|f| f.split(',').collect());

    for (name, backend_config) in &config.backends {
        if !backend_config.enabled {
            continue;
        }

        if let Some(ref names) = filter_names {
            if !names.contains(&name.as_str()) {
                continue;
            }
        }

        let retry_policy = get_retry_policy(backend_config, &config.defaults);
        match create_backend(name, backend_config, retry_policy) {
            Ok(backend) => {
                if backend.is_available() {
                    backends.push(backend);
                } else {
                    eprintln!("{} Backend {} is not available", "warning:".yellow(), name);
                }
            }
            Err(e) => {
                eprintln!(
                    "{} Failed to create backend {}: {}",
                    "warning:".yellow(),
                    name,
                    e
                );
            }
        }
    }

    if backends.is_empty() {
        anyhow::bail!("No backends available");
    }

    Ok(backends)
}

pub async fn run_query(
    backends: &[Arc<dyn Backend>],
    prompt: &str,
    cwd: &Path,
    config: &Config,
) -> Result<Vec<QueryResult>> {
    run_query_with_config(backends, prompt, cwd, config).await
}

pub async fn run_query_with_config(
    backends: &[Arc<dyn Backend>],
    prompt: &str,
    cwd: &Path,
    config: &Config,
) -> Result<Vec<QueryResult>> {
    let cwd = crate::utils::canonicalize_async(cwd).await;
    let prompt: Arc<str> = Arc::from(prompt);
    let cwd: Arc<Path> = Arc::from(cwd.as_path());
    let config = Arc::new(config.clone());
    let parallel = config.defaults.parallel;

    let pb = ProgressBar::new(backends.len() as u64);
    pb.set_style(
        ProgressStyle::default_bar()
            .template("{spinner:.green} [{bar:40.cyan/blue}] {pos}/{len} {msg}")
            .expect("hardcoded progress bar template should be valid")
            .progress_chars("#>-"),
    );

    let query_one = |backend: Arc<dyn Backend>,
                     prompt: Arc<str>,
                     cwd: Arc<Path>,
                     config: Arc<Config>,
                     pb: ProgressBar| async move {
        let backend_name = backend.name().to_string();
        pb.set_message(format!("Querying {}...", backend_name));

        let ctx = step_context_for_backend(&prompt, &cwd, &config, &backend_name);
        let timeout_duration = ctx
            .timeout
            .expect("step_context_for_backend always sets timeout");
        let timeout = timeout_duration.as_secs();

        let start = Instant::now();
        let result = tokio::time::timeout(timeout_duration, backend.query(ctx)).await;
        let elapsed_ms = start.elapsed().as_millis() as u64;

        pb.inc(1);

        match result {
            Ok(Ok(query_output)) => QueryResult {
                backend: backend_name.clone(),
                output: query_output.stdout,
                success: true,
                elapsed_ms,
                error: None,
            },
            Ok(Err(e)) => QueryResult {
                backend: backend_name.clone(),
                output: format!("Error: {}", e),
                success: false,
                elapsed_ms,
                error: Some(e),
            },
            Err(_) => {
                let timeout_err = BackendError::Timeout {
                    message: format!("Timeout ({}s)", timeout),
                    elapsed_ms,
                };
                QueryResult {
                    backend: backend_name,
                    output: format!("Error: {}", timeout_err),
                    success: false,
                    elapsed_ms,
                    error: Some(timeout_err),
                }
            }
        }
    };

    let results = if parallel {
        let futures: Vec<_> = backends
            .iter()
            .map(|backend| {
                query_one(
                    Arc::clone(backend),
                    Arc::clone(&prompt),
                    Arc::clone(&cwd),
                    Arc::clone(&config),
                    pb.clone(),
                )
            })
            .collect();
        join_all(futures).await
    } else {
        let mut results = Vec::new();
        for backend in backends {
            let result = query_one(
                Arc::clone(backend),
                Arc::clone(&prompt),
                Arc::clone(&cwd),
                Arc::clone(&config),
                pb.clone(),
            )
            .await;
            results.push(result);
        }
        results
    };

    pb.finish_and_clear();

    Ok(results)
}

/// Print verbose debug info before running a query
pub fn print_verbose_header(prompt: &str, backends: &[Arc<dyn Backend>], cwd: &Path) {
    println!("{}", "=== VERBOSE MODE ===".cyan().bold());
    println!();
    println!("{} {}", "Working directory:".dimmed(), cwd.display());
    println!(
        "{} {}",
        "Backends:".dimmed(),
        backends
            .iter()
            .map(|b| b.name())
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!();
    println!("{}", "Prompt:".dimmed());
    println!("{}", "-".repeat(50).dimmed());
    println!("{}", prompt);
    println!("{}", "-".repeat(50).dimmed());
    println!();
}

/// Print verbose timing info after results
pub fn print_verbose_timing(results: &[QueryResult]) {
    println!();
    println!("{}", "=== TIMING ===".cyan().bold());
    for result in results {
        let status = if result.success {
            "OK".green()
        } else {
            "FAIL".red()
        };
        let time = format_duration(result.elapsed_ms);
        let chars = result.output.len();
        println!(
            "  {} {} ({}, {} chars)",
            result.backend.bold(),
            status,
            time,
            chars
        );
    }
    println!();
}

fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{}ms", ms)
    } else if ms < 60000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{:.1}m", ms as f64 / 60000.0)
    }
}

pub fn list_backends(config: &Config) -> Result<()> {
    println!("{}", "Available backends:".bold());
    println!();

    for (name, backend_config) in &config.backends {
        let status = if backend_config.enabled {
            "enabled".green()
        } else {
            "disabled".red()
        };

        let retry_policy = get_retry_policy(backend_config, &config.defaults);
        let available = match create_backend(name, backend_config, retry_policy) {
            Ok(b) if b.is_available() => "available".green(),
            _ => "not available".yellow(),
        };

        println!("  {} - {} ({})", name.bold(), status, available);

        if let Some(ref cmd) = backend_config.command {
            println!("    command: {} {}", cmd, backend_config.args.join(" "));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;

    /// Assert that warmup left a fresh, probed cache entry for `name`.
    ///
    /// Whether a provider reports available depends on what is installed and
    /// running on the machine executing the suite, so warmup's contract is that
    /// every enabled backend ends up probed and fresh in the cache - not that
    /// any particular provider is reachable.
    /// The key `name` is filed under given `config`, matching what
    /// `create_backend` and `warmup_backends` derive. A test that runs warmup
    /// over a real `Config` must look entries up this way; `BackendKey::for_test`
    /// builds a *default* configuration and will not match.
    fn key_from(config: &Config, name: &str) -> BackendKey {
        let cfg = config
            .backends
            .get(name)
            .unwrap_or_else(|| panic!("backend {name} is not configured"));
        BackendKey::new(name, cfg, &get_retry_policy(cfg, &config.defaults))
    }

    fn assert_probed(key: &BackendKey) {
        let name = key.name();
        let cache = get_backend_cache();
        let lock = cache.read().expect("backend cache lock poisoned");
        let entry = lock
            .get(key)
            .unwrap_or_else(|| panic!("warmup left no cache entry for {name}"));
        assert!(
            is_cache_entry_fresh(entry, health_cache_ttl()),
            "cache entry for {name} is stale"
        );
        assert!(
            entry.health.is_some(),
            "warmup left {name} unprobed (health is None)"
        );
    }

    // ── effective_timeout tests (FR-23) ──

    #[test]
    fn test_effective_timeout_step_overrides_all() {
        let config = Config::default();
        assert_eq!(
            effective_timeout(Some(Duration::from_secs(10)), "gemini", &config),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn test_effective_timeout_backend_overrides_global() {
        let mut config = Config::default();
        config.backends.get_mut("gemini").unwrap().timeout = Some(Duration::from_secs(60));
        assert_eq!(
            effective_timeout(None, "gemini", &config),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn test_effective_timeout_global_only() {
        let mut config = Config::default();
        config.defaults.timeout = Some(Duration::from_secs(30));
        assert_eq!(
            effective_timeout(None, "codex", &config),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn test_effective_timeout_fallback_default() {
        let config = Config::default();
        // None at every layer → DEFAULT_TIMEOUT (300s)
        assert_eq!(
            effective_timeout(None, "nonexistent-backend", &config),
            DEFAULT_TIMEOUT
        );
    }

    #[test]
    fn test_effective_timeout_zero_is_sentinel() {
        let mut config = Config::default();
        // Set global to 0 → maps to NO_TIMEOUT
        config.defaults.timeout = Some(Duration::from_secs(0));
        assert_eq!(effective_timeout(None, "codex", &config), NO_TIMEOUT);
    }

    #[test]
    fn test_effective_timeout_backend_absent_falls_through() {
        let mut config = Config::default();
        config.defaults.timeout = Some(Duration::from_secs(45));
        assert_eq!(
            effective_timeout(None, "unknown-backend", &config),
            Duration::from_secs(45)
        );
    }

    #[test]
    fn test_step_context_for_backend_uses_backend_model() {
        let mut config = Config::default();
        config
            .backends
            .get_mut("ollama")
            .expect("default ollama backend exists")
            .model = Some("custom-model".to_string());

        let cwd = Path::new("/tmp");
        let ctx = step_context_for_backend("hello", cwd, &config, "ollama");

        assert_eq!(ctx.prompt, "hello");
        assert_eq!(ctx.cwd, cwd);
        assert_eq!(ctx.model, Some("custom-model"));
    }

    #[test]
    fn test_step_context_for_backend_uses_backend_timeout() {
        let mut config = Config::default();
        config
            .backends
            .get_mut("ollama")
            .expect("default ollama backend exists")
            .timeout = Some(Duration::from_secs(42));

        let ctx = step_context_for_backend("hello", Path::new("/tmp"), &config, "ollama");

        assert_eq!(ctx.timeout, Some(Duration::from_secs(42)));
    }

    #[test]
    fn test_step_context_for_backend_falls_back_to_default_timeout() {
        let mut config = Config::default();
        config.defaults.timeout = Some(Duration::from_secs(17));
        config
            .backends
            .get_mut("ollama")
            .expect("default ollama backend exists")
            .timeout = None;

        let ctx = step_context_for_backend("hello", Path::new("/tmp"), &config, "ollama");

        assert_eq!(ctx.timeout, Some(Duration::from_secs(17)));
    }

    #[test]
    fn test_step_context_for_backend_preserves_phase1_defaults() {
        let config = Config::default();
        let ctx = step_context_for_backend("hello", Path::new("/tmp"), &config, "ollama");

        assert!(ctx.history.is_empty());
        assert!(ctx.sandbox.is_none());
        assert!(ctx.schema.is_none());
        assert!(ctx.options.is_none());
    }

    #[test]
    fn test_step_context_for_backend_preserves_zero_as_no_timeout() {
        let mut config = Config::default();
        config.defaults.timeout = Some(Duration::from_secs(0));
        config
            .backends
            .get_mut("ollama")
            .expect("default ollama backend exists")
            .timeout = None;

        let ctx = step_context_for_backend("hello", Path::new("/tmp"), &config, "ollama");

        assert_eq!(ctx.timeout, Some(Duration::from_secs(365 * 24 * 60 * 60)));
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RecordedContext {
        prompt: String,
        model: Option<String>,
        timeout: Option<Duration>,
    }

    struct RecordingBackend {
        observed: std::sync::Arc<std::sync::Mutex<Option<RecordedContext>>>,
    }

    #[async_trait]
    impl Backend for RecordingBackend {
        fn name(&self) -> &str {
            "ollama"
        }

        async fn query(
            &self,
            ctx: StepContext<'_>,
        ) -> std::result::Result<QueryOutput, BackendError> {
            *self.observed.lock().expect("recording mutex poisoned") = Some(RecordedContext {
                prompt: ctx.prompt.to_string(),
                model: ctx.model.map(str::to_string),
                timeout: ctx.timeout,
            });

            Ok(QueryOutput::from_text(
                "ok".to_string(),
                "ollama",
                Duration::ZERO,
            ))
        }

        fn is_available(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn test_run_query_with_config_passes_step_context_model_and_timeout() {
        let observed = std::sync::Arc::new(std::sync::Mutex::new(None));
        let backend: Arc<dyn Backend> = Arc::new(RecordingBackend {
            observed: Arc::clone(&observed),
        });
        let mut config = Config::default();
        config.defaults.parallel = false;
        let backend_config = config
            .backends
            .get_mut("ollama")
            .expect("default ollama backend exists");
        backend_config.model = Some("run-query-model".to_string());
        backend_config.timeout = Some(Duration::from_secs(13));

        let results = run_query_with_config(&[backend], "hello", Path::new("."), &config)
            .await
            .expect("run query succeeds");

        assert_eq!(results.len(), 1);
        assert!(results[0].success);
        assert_eq!(results[0].output, "ok");
        assert_eq!(
            *observed.lock().expect("recording mutex poisoned"),
            Some(RecordedContext {
                prompt: "hello".to_string(),
                model: Some("run-query-model".to_string()),
                timeout: Some(Duration::from_secs(13)),
            })
        );
    }

    #[test]
    fn test_query_output_from_text() {
        let output = QueryOutput::from_text("hello world".to_string(), "test", Duration::ZERO);
        assert_eq!(output.stdout, "hello world");
        assert!(output.stderr.is_none());
        assert!(output.exit_code.is_none());
        assert_eq!(output.backend, "test");
        assert_eq!(output.duration, Duration::ZERO);
        assert!(output.model.is_none());
        assert!(output.usage.is_none());
        assert!(output.structured.is_none());
    }

    #[test]
    fn test_query_output_from_process_with_stderr() {
        let output = QueryOutput::from_process(
            "stdout content".to_string(),
            "stderr content".to_string(),
            0,
            "test",
            Duration::ZERO,
        );
        assert_eq!(output.stdout, "stdout content");
        assert_eq!(output.stderr, Some("stderr content".to_string()));
        assert_eq!(output.exit_code, Some(0));
        assert_eq!(output.backend, "test");
    }

    #[test]
    fn test_query_output_from_process_empty_stderr_normalized() {
        let output = QueryOutput::from_process(
            "stdout".to_string(),
            "".to_string(),
            0,
            "test",
            Duration::ZERO,
        );
        assert_eq!(output.stdout, "stdout");
        assert!(output.stderr.is_none());
        assert_eq!(output.exit_code, Some(0));
    }

    #[test]
    fn test_query_output_from_process_empty_stdout() {
        let output =
            QueryOutput::from_process("".to_string(), "".to_string(), 0, "test", Duration::ZERO);
        assert_eq!(output.stdout, "");
        assert!(output.stderr.is_none());
        assert_eq!(output.exit_code, Some(0));
    }

    #[test]
    fn test_token_usage_new_computes_total() {
        let usage = TokenUsage::new(10, 20);
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 20);
        assert_eq!(usage.total_tokens, 30);
    }

    #[test]
    fn test_token_usage_new_saturates_on_overflow() {
        let usage = TokenUsage::new(u32::MAX, 1);
        assert_eq!(usage.prompt_tokens, u32::MAX);
        assert_eq!(usage.completion_tokens, 1);
        assert_eq!(usage.total_tokens, u32::MAX);
    }

    #[test]
    fn test_token_usage_default_zero() {
        let usage = TokenUsage::default();
        assert_eq!(usage.prompt_tokens, 0);
        assert_eq!(usage.completion_tokens, 0);
        assert_eq!(usage.total_tokens, 0);
    }

    #[test]
    fn test_token_usage_saturating_add() {
        let a = TokenUsage::new(100, 200);
        let b = TokenUsage::new(50, 75);
        let sum = a.saturating_add(&b);
        assert_eq!(sum.prompt_tokens, 150);
        assert_eq!(sum.completion_tokens, 275);
        assert_eq!(sum.total_tokens, 425);

        let big = TokenUsage::new(u32::MAX, u32::MAX);
        let overflow = big.saturating_add(&TokenUsage::new(1, 1));
        assert_eq!(overflow.prompt_tokens, u32::MAX);
        assert_eq!(overflow.completion_tokens, u32::MAX);
        assert_eq!(overflow.total_tokens, u32::MAX);
    }

    #[test]
    fn test_token_usage_new_defaults_new_optionals_to_none() {
        let usage = TokenUsage::new(10, 20);
        assert_eq!(usage.cached_tokens, None);
        assert_eq!(usage.reasoning_tokens, None);
    }

    #[test]
    fn test_token_usage_default_is_all_zero_and_none() {
        let usage = TokenUsage::default();
        assert_eq!(usage.prompt_tokens, 0);
        assert_eq!(usage.completion_tokens, 0);
        assert_eq!(usage.total_tokens, 0);
        assert_eq!(usage.cached_tokens, None);
        assert_eq!(usage.reasoning_tokens, None);
    }

    #[test]
    fn test_token_usage_with_cached_sets_field() {
        let usage = TokenUsage::new(10, 20).with_cached(Some(7));
        assert_eq!(usage.cached_tokens, Some(7));
        assert_eq!(usage.prompt_tokens, 10);
    }

    #[test]
    fn test_token_usage_with_reasoning_sets_field() {
        let usage = TokenUsage::new(10, 20).with_reasoning(Some(13));
        assert_eq!(usage.reasoning_tokens, Some(13));
        assert_eq!(usage.completion_tokens, 20);
    }

    #[test]
    fn test_token_usage_with_cached_none_is_idempotent() {
        let usage = TokenUsage::new(10, 20)
            .with_cached(Some(7))
            .with_cached(None);
        assert_eq!(usage.cached_tokens, None);
    }

    #[test]
    fn test_token_usage_total_excludes_cached_and_reasoning() {
        let usage = TokenUsage::new(100, 50)
            .with_cached(Some(40))
            .with_reasoning(Some(20));
        assert_eq!(usage.total_tokens, 150);
    }

    #[test]
    fn test_token_usage_saturating_add_folds_optionals() {
        let a = TokenUsage::new(10, 20).with_cached(Some(5));
        let b = TokenUsage::new(3, 4).with_cached(Some(7));
        let sum = a.saturating_add(&b);
        assert_eq!(sum.cached_tokens, Some(12));

        let sum_none_left = a.saturating_add(&TokenUsage::new(1, 2));
        assert_eq!(sum_none_left.cached_tokens, Some(5));

        let sum_none_right = TokenUsage::new(1, 2).saturating_add(&a);
        assert_eq!(sum_none_right.cached_tokens, Some(5));

        let sum_none_none = TokenUsage::new(1, 2).saturating_add(&TokenUsage::new(3, 4));
        assert_eq!(sum_none_none.cached_tokens, None);

        // reasoning_tokens follows same logic
        let ra = TokenUsage::new(10, 20).with_reasoning(Some(5));
        let rb = TokenUsage::new(3, 4).with_reasoning(Some(7));
        assert_eq!(ra.saturating_add(&rb).reasoning_tokens, Some(12));

        let rsum_none_left = ra.saturating_add(&TokenUsage::new(1, 2));
        assert_eq!(rsum_none_left.reasoning_tokens, Some(5));

        let rsum_none_right = TokenUsage::new(1, 2).saturating_add(&ra);
        assert_eq!(rsum_none_right.reasoning_tokens, Some(5));

        let rsum_none_none = TokenUsage::new(1, 2).saturating_add(&TokenUsage::new(3, 4));
        assert_eq!(rsum_none_none.reasoning_tokens, None);
    }

    #[test]
    fn test_token_usage_saturating_add_clamps_optional_overflow() {
        let a = TokenUsage::new(0, 0).with_cached(Some(u32::MAX));
        let sum = a.saturating_add(&TokenUsage::new(0, 0).with_cached(Some(1)));
        assert_eq!(sum.cached_tokens, Some(u32::MAX));

        let ra = TokenUsage::new(0, 0).with_reasoning(Some(u32::MAX));
        let rsum = ra.saturating_add(&TokenUsage::new(0, 0).with_reasoning(Some(1)));
        assert_eq!(rsum.reasoning_tokens, Some(u32::MAX));
    }

    #[test]
    fn test_token_usage_saturating_add_preserves_total_invariant() {
        let a = TokenUsage::new(10, 20);
        let b = TokenUsage::new(3, 4)
            .with_cached(Some(1))
            .with_reasoning(Some(2));
        let sum = a.saturating_add(&b);
        // total_tokens is prompt + completion only; cached/reasoning don't leak in
        assert_eq!(sum.prompt_tokens, 13);
        assert_eq!(sum.completion_tokens, 24);
        assert_eq!(sum.total_tokens, 37);
        assert_eq!(sum.cached_tokens, Some(1));
        assert_eq!(sum.reasoning_tokens, Some(2));
    }

    #[test]
    fn test_query_output_from_text_populates_backend_and_duration() {
        let output = QueryOutput::from_text("ok".to_string(), "claude", Duration::from_millis(100));
        assert_eq!(output.backend, "claude");
        assert_eq!(output.duration, Duration::from_millis(100));
        assert!(output.structured.is_none());
    }

    #[test]
    fn test_query_output_from_process_populates_backend_and_duration() {
        let output = QueryOutput::from_process(
            "stdout".to_string(),
            "".to_string(),
            0,
            "gemini",
            Duration::from_millis(250),
        );
        assert_eq!(output.backend, "gemini");
        assert_eq!(output.duration, Duration::from_millis(250));
        assert!(output.structured.is_none());
    }

    #[test]
    fn test_query_output_with_model_some() {
        let output = QueryOutput::from_text("ok".to_string(), "claude", Duration::ZERO)
            .with_model(Some("sonnet"));
        assert_eq!(output.model, Some("sonnet".to_string()));
    }

    #[test]
    fn test_query_output_with_model_none() {
        let output = QueryOutput::from_text("ok".to_string(), "claude", Duration::ZERO)
            .with_model(None::<String>);
        assert!(output.model.is_none());
    }

    #[test]
    fn test_query_output_with_usage_some() {
        let output = QueryOutput::from_text("ok".to_string(), "claude", Duration::ZERO)
            .with_usage(Some(TokenUsage::new(5, 10)));
        assert_eq!(
            output.usage,
            Some(TokenUsage {
                prompt_tokens: 5,
                completion_tokens: 10,
                total_tokens: 15,
                ..Default::default()
            })
        );
    }

    #[test]
    fn test_query_output_with_usage_none() {
        let output =
            QueryOutput::from_text("ok".to_string(), "claude", Duration::ZERO).with_usage(None);
        assert!(output.usage.is_none());
    }

    #[test]
    fn test_query_output_with_structured_some() {
        let value = serde_json::json!({"a": 1});
        let output = QueryOutput::from_text("ok".to_string(), "claude", Duration::ZERO)
            .with_structured(Some(value.clone()));
        assert_eq!(output.structured, Some(value));
    }

    #[test]
    fn test_query_output_with_structured_none() {
        let output = QueryOutput::from_text("ok".to_string(), "claude", Duration::ZERO)
            .with_structured(None);
        assert!(output.structured.is_none());
    }

    #[test]
    fn test_backend_error_retryable() {
        assert!(BackendError::Timeout {
            message: "timed out".into(),
            elapsed_ms: 5000
        }
        .is_retryable());
        assert!(BackendError::RateLimit {
            message: "429".into(),
            retry_after_ms: None
        }
        .is_retryable());
        assert!(BackendError::Network {
            message: "refused".into()
        }
        .is_retryable());
    }

    #[test]
    fn test_backend_error_not_retryable() {
        assert!(!BackendError::Auth {
            message: "bad key".into()
        }
        .is_retryable());
        assert!(!BackendError::Parse {
            message: "invalid json".into()
        }
        .is_retryable());
        assert!(!BackendError::ExecutionFailed {
            message: "failed".into(),
            exit_code: Some(1)
        }
        .is_retryable());
        assert!(!BackendError::Unavailable {
            message: "gone".into()
        }
        .is_retryable());
        assert!(!BackendError::Config {
            message: "bad config".into()
        }
        .is_retryable());
    }

    #[test]
    fn test_backend_error_display() {
        let err = BackendError::Timeout {
            message: "request took too long".into(),
            elapsed_ms: 30000,
        };
        assert_eq!(err.to_string(), "timeout: request took too long");

        let err = BackendError::RateLimit {
            message: "429 Too Many Requests".into(),
            retry_after_ms: Some(5000),
        };
        assert_eq!(err.to_string(), "rate limited: 429 Too Many Requests");

        let err = BackendError::ExecutionFailed {
            message: "process exited".into(),
            exit_code: Some(1),
        };
        assert_eq!(err.to_string(), "execution failed: process exited");
    }

    struct HealthCheckBackend {
        available: bool,
    }

    #[async_trait]
    impl Backend for HealthCheckBackend {
        fn name(&self) -> &str {
            "health-check-mock"
        }
        async fn query(
            &self,
            _ctx: StepContext<'_>,
        ) -> std::result::Result<QueryOutput, BackendError> {
            Ok(QueryOutput::from_text(
                "ok".into(),
                "health-check-mock",
                Duration::from_secs(0),
            ))
        }
        fn is_available(&self) -> bool {
            self.available
        }
        // Deliberately NOT overriding health_check — using default impl
    }

    #[tokio::test]
    async fn test_health_check_default_returns_ok_when_available() {
        let backend = HealthCheckBackend { available: true };
        let result = backend.health_check().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_health_check_default_returns_err_when_unavailable() {
        let backend = HealthCheckBackend { available: false };
        let result = backend.health_check().await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            BackendError::Unavailable { .. }
        ));
    }

    #[tokio::test]
    async fn test_health_status_constructors() {
        let _guard = acquire_test_lock().await;
        let available = HealthStatus::new_available();
        assert!(available.available);
        assert!(available.version.is_none());
        assert!(available.unusable_flags.is_empty());
        assert!(available.models.is_empty());

        let unavailable = HealthStatus::new_unavailable();
        assert!(!unavailable.available);
        assert!(unavailable.version.is_none());
        assert!(unavailable.unusable_flags.is_empty());
        assert!(unavailable.models.is_empty());

        // Verify they round-trip through cache correctly
        set_mock_health(
            &BackendKey::for_test("test-avail"),
            HealthStatus::new_available(),
        );
        assert!(Engine::is_backend_available(&BackendKey::for_test(
            "test-avail"
        )));

        set_mock_health(
            &BackendKey::for_test("test-unavail"),
            HealthStatus::new_unavailable(),
        );
        assert!(!Engine::is_backend_available(&BackendKey::for_test(
            "test-unavail"
        )));
    }

    #[tokio::test]
    async fn test_is_available_returns_false_for_empty_cache() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();
        assert!(!Engine::is_backend_available(&BackendKey::for_test(
            "nonexistent"
        )));
        assert!(!Engine::is_backend_available(&BackendKey::for_test(
            "ollama"
        )));
        assert!(!Engine::is_backend_available(&BackendKey::for_test("")));
    }

    #[tokio::test]
    async fn test_health_cache_basic_read_write() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();
        assert!(!Engine::is_backend_available(&BackendKey::for_test(
            "test-backend"
        )));

        set_mock_health(
            &BackendKey::for_test("test-backend"),
            HealthStatus::new_available(),
        );
        assert!(Engine::is_backend_available(&BackendKey::for_test(
            "test-backend"
        )));

        clear_health_cache();
        assert!(!Engine::is_backend_available(&BackendKey::for_test(
            "test-backend"
        )));
    }

    #[tokio::test]
    async fn test_is_available_cache_only_no_syscalls() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        struct MockSyscallBackend {
            probe_counter: std::sync::Arc<std::sync::atomic::AtomicUsize>,
            key: BackendKey,
        }

        #[async_trait]
        impl Backend for MockSyscallBackend {
            fn name(&self) -> &str {
                "mock-syscall"
            }
            async fn query(
                &self,
                _ctx: StepContext<'_>,
            ) -> std::result::Result<QueryOutput, BackendError> {
                unimplemented!()
            }
            fn is_available(&self) -> bool {
                Engine::is_backend_available(&self.key)
            }
            async fn health_check(&self) -> std::result::Result<HealthStatus, BackendError> {
                self.probe_counter
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(HealthStatus::new_available())
            }
        }

        let probe_counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = MockSyscallBackend {
            probe_counter: probe_counter.clone(),
            key: BackendKey::for_test("mock-syscall"),
        };

        // Before warmup, it must return false, and NO probe should have been executed.
        assert!(!backend.is_available());
        assert_eq!(probe_counter.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Set mock health directly. is_available should now be true, and still NO probe executed (no syscalls).
        set_mock_health(
            &BackendKey::for_test("mock-syscall"),
            HealthStatus::new_available(),
        );
        assert!(backend.is_available());
        assert_eq!(probe_counter.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_warmup_backends_parallel() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let mut config = Config::default();
        // Enable ollama
        config.backends.insert(
            "ollama".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                ..Default::default()
            },
        );

        Engine::warmup_backends(&config).await.unwrap();

        // Assert that warmup probed ollama and recorded the result
        assert_probed(&key_from(&config, "ollama"));
    }

    #[tokio::test]
    async fn test_warmup_backends_idempotence() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let mut config = Config::default();
        config.backends.insert(
            "ollama".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                ..Default::default()
            },
        );

        // Run warmup first time — ollama is probed and the result recorded.
        Engine::warmup_backends(&config).await.unwrap();
        assert_probed(&key_from(&config, "ollama"));

        // Overwrite with Some(unavailable) — simulating a probed-but-unhealthy entry.
        set_mock_health(
            &key_from(&config, "ollama"),
            HealthStatus::new_unavailable(),
        );
        assert!(!Engine::is_backend_available(&key_from(&config, "ollama")));

        // Run warmup second time. Since ollama's health is Some(_) (already probed),
        // warmup skips it — status stays unavailable and is NOT re-probed.
        Engine::warmup_backends(&config).await.unwrap();
        assert!(!Engine::is_backend_available(&key_from(&config, "ollama")));

        // Conversely, if we reset health back to None (unprobed), warmup MUST re-probe.
        // This guards against the CONSTRUCTED_BACKENDS-era bug where a pre-populated
        // entry from create_backend would cause warmup to skip and leave the backend
        // marked unavailable forever.
        {
            let cache = get_backend_cache();
            let mut lock = cache.write().expect("backend cache lock poisoned");
            lock.get_mut(&key_from(&config, "ollama"))
                .expect("ollama should be cached")
                .health = None;
        }
        assert!(!Engine::is_backend_available(&key_from(&config, "ollama")));
        Engine::warmup_backends(&config).await.unwrap();
        // warmup must re-probe entries whose health is None
        assert_probed(&key_from(&config, "ollama"));
    }

    #[tokio::test]
    async fn test_warmup_backends_empty() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let mut config = Config::default();
        config.backends.clear();
        Engine::warmup_backends(&config).await.unwrap();

        // Assert that nothing was populated in the cache
        let cache = get_backend_cache();
        let lock = cache.read().expect("backend cache lock poisoned");
        assert!(lock.is_empty());
    }

    #[tokio::test]
    async fn test_warmup_lifecycle_roundtrip() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let mut config = Config::default();
        config.backends.insert(
            "ollama".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                ..Default::default()
            },
        );

        // Step 1: warmup → ollama is probed and recorded
        Engine::warmup_backends(&config).await.unwrap();
        assert_probed(&key_from(&config, "ollama"));

        // Step 2: clear health cache only → ollama should NOT be available
        // (constructed backends remain intact, but health status is gone)
        if let Some(cache) = BACKEND_CACHE.get() {
            let mut lock = cache.write().expect("backend cache lock poisoned");
            lock.clear();
        }
        assert!(!Engine::is_backend_available(&key_from(&config, "ollama")));

        // Step 3: warmup again → ollama is probed and recorded again
        Engine::warmup_backends(&config).await.unwrap();
        assert_probed(&key_from(&config, "ollama"));

        // Step 4: get_backends should include ollama. It filters on availability,
        // which depends on whether ollama is actually running here, so pin the
        // health status to exercise the selection logic itself.
        set_mock_health(&key_from(&config, "ollama"), HealthStatus::new_available());
        let backends = super::get_backends(&config, None).unwrap();
        let names: Vec<&str> = backends.iter().map(|b| b.name()).collect();
        assert!(
            names.contains(&"ollama"),
            "Expected ollama in get_backends result, got: {:?}",
            names
        );
    }

    #[tokio::test]
    async fn test_warmup_populates_unified_cache() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let mut config = Config::default();
        config.backends.insert(
            "ollama".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                ..Default::default()
            },
        );

        // Before warmup, unified cache should not have ollama yet
        let pre_cache = get_backend_cache();
        assert!(!pre_cache
            .read()
            .expect("lock poisoned")
            .contains_key(&key_from(&config, "ollama")));

        Engine::warmup_backends(&config).await.unwrap();

        // After warmup, ollama should be in BACKEND_CACHE
        let cache = get_backend_cache();
        let lock = cache.read().expect("lock poisoned");
        assert!(
            lock.contains_key(&key_from(&config, "ollama")),
            "Expected ollama in BACKEND_CACHE after warmup"
        );

        // Verify the cached backend reports the same name
        if let Some(entry) = lock.get(&key_from(&config, "ollama")) {
            assert_eq!(entry.backend.name(), "ollama");
        }
    }

    #[tokio::test]
    async fn test_warmup_backends_mixed_enabled_disabled() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let mut config = Config::default();
        // Start with empty backends to control what gets warmed up
        config.backends.clear();

        // Add ollama as enabled
        config.backends.insert(
            "ollama".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                ..Default::default()
            },
        );
        // Add claude as disabled
        config.backends.insert(
            "claude".to_string(),
            crate::config::BackendConfig {
                enabled: false,
                command: Some("echo".to_string()),
                args: vec!["hello".to_string()],
                ..Default::default()
            },
        );

        Engine::warmup_backends(&config).await.unwrap();

        // ollama should be probed (it was enabled and health-checked)
        assert_probed(&key_from(&config, "ollama"));

        // claude should NOT be in the health cache (it was disabled)
        // Note: is_backend_available returns false for any backend not in the cache
        assert!(
            !Engine::is_backend_available(&key_from(&config, "claude")),
            "claude (disabled) should not be available after warmup"
        );

        // Scoped to the keys this test owns. The cache is process-global and
        // `create_backend` writes to it, so tests in conductor/spawn/team can add
        // entries concurrently - asserting on its total size asserts something no
        // test can control.
        let cache = get_backend_cache();
        let lock = cache.read().expect("backend cache lock poisoned");
        assert!(
            lock.contains_key(&key_from(&config, "ollama")),
            "Cache should contain ollama"
        );
        assert!(
            !lock.contains_key(&key_from(&config, "claude")),
            "Cache should NOT contain claude"
        );
    }

    #[tokio::test]
    async fn test_warmup_backends_health_check_failure() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let mut config = Config::default();
        config.backends.clear();
        // Add a backend configured with a non-existent command so health_check fails
        config.backends.insert(
            "gemini".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                command: Some("nonexistent-health-check-binary".to_string()),
                args: vec!["--version".to_string()],
                ..Default::default()
            },
        );

        // Warmup should handle the health check failure gracefully
        Engine::warmup_backends(&config).await.unwrap();

        // Backend should be marked as unavailable in the cache
        assert!(
            !Engine::is_backend_available(&key_from(&config, "gemini")),
            "gemini should be unavailable after failed health check"
        );

        // Verify the cache has the entry with available = false
        let cache = get_backend_cache();
        let lock = cache.read().expect("backend cache lock poisoned");
        let status = lock
            .get(&key_from(&config, "gemini"))
            .expect("gemini should be in cache");
        let health = status
            .health
            .as_ref()
            .expect("gemini should have been probed by warmup");
        assert!(
            !health.available,
            "gemini health status should be unavailable"
        );
    }

    #[tokio::test]
    async fn test_codex_health_check_cached() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let path = write_exec_script(b"#!/bin/sh\necho 'codex-cli 0.118.0'\n");

        let mut config = Config::default();
        config.backends.clear();
        config.backends.insert(
            "codex".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                command: Some(path.to_string_lossy().into_owned()),
                ..Default::default()
            },
        );

        Engine::warmup_backends(&config).await.unwrap();

        let cache = get_backend_cache();
        let lock = cache.read().expect("backend cache lock poisoned");
        let status = lock
            .get(&key_from(&config, "codex"))
            .expect("codex should be in cache");
        let health = status
            .health
            .as_ref()
            .expect("codex should have been probed by warmup");
        assert_eq!(health.version, Some("0.118.0".to_string()));
        assert_eq!(
            health.unusable_flags,
            vec![
                "--output-schema",
                "-o",
                "--ephemeral",
                "--ignore-user-config",
                "--ignore-rules"
            ]
        );
    }

    #[tokio::test]
    async fn test_warmup_unknown_backend_skipped() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let mut config = Config::default();
        config.backends.clear();
        // Add a real backend that will succeed
        config.backends.insert(
            "ollama".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                ..Default::default()
            },
        );
        // Add an unknown backend that create_backend will reject
        config.backends.insert(
            "nonexistent-backend-name".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                command: Some("echo".to_string()),
                ..Default::default()
            },
        );

        // Warmup should handle the unknown backend gracefully
        // (print warning, skip it) and still warm up ollama
        Engine::warmup_backends(&config).await.unwrap();

        // ollama should be probed
        assert_probed(&key_from(&config, "ollama"));

        // Unknown backend should not be in the cache
        assert!(!Engine::is_backend_available(&BackendKey::for_test(
            "nonexistent-backend-name"
        )));

        // Scoped to the keys this test owns; see the note in the disabled-backend
        // test above on why the cache's total size is not this test's to assert.
        let cache = get_backend_cache();
        let lock = cache.read().expect("backend cache lock poisoned");
        assert!(lock.contains_key(&key_from(&config, "ollama")));
        assert!(
            !lock.contains_key(&BackendKey::for_test("nonexistent-backend-name")),
            "unknown backend must not be cached"
        );
    }

    #[tokio::test]
    async fn test_clear_health_cache_idempotent() {
        let _guard = acquire_test_lock().await;
        // Clear when both caches are not yet initialized
        clear_health_cache();
        clear_health_cache();
        clear_health_cache();

        // After triple-clear, cache should be empty, is_backend_available returns false
        assert!(!Engine::is_backend_available(&BackendKey::for_test(
            "anything"
        )));

        // Now populate and clear again
        set_mock_health(&BackendKey::for_test("test"), HealthStatus::new_available());
        assert!(Engine::is_backend_available(&BackendKey::for_test("test")));

        clear_health_cache();
        assert!(!Engine::is_backend_available(&BackendKey::for_test("test")));

        // Double-clear after population
        clear_health_cache();
        assert!(!Engine::is_backend_available(&BackendKey::for_test("test")));
    }

    #[tokio::test]
    async fn test_get_backends_with_filter() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        // Setup: warmup multiple backends
        let mut config = Config::default();
        config.backends.clear();
        config.backends.insert(
            "ollama".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                ..Default::default()
            },
        );
        config.backends.insert(
            "gemini".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                command: Some("echo".to_string()),
                args: vec!["hello".to_string()],
                ..Default::default()
            },
        );

        Engine::warmup_backends(&config).await.unwrap();
        assert_probed(&key_from(&config, "ollama"));
        assert_probed(&key_from(&config, "gemini"));

        // get_backends drops anything the health cache reports as unavailable,
        // which depends on what is installed here. Pin both so the assertions
        // below measure the filter, not the machine.
        set_mock_health(&key_from(&config, "ollama"), HealthStatus::new_available());
        set_mock_health(&key_from(&config, "gemini"), HealthStatus::new_available());

        // Filter for ollama only
        let backends = super::get_backends(&config, Some("ollama")).unwrap();
        assert_eq!(backends.len(), 1, "Expected 1 backend with ollama filter");
        assert_eq!(backends[0].name(), "ollama");

        // Filter for both backends
        let backends = super::get_backends(&config, Some("ollama,gemini")).unwrap();
        assert_eq!(
            backends.len(),
            2,
            "Expected 2 backends with ollama,gemini filter"
        );
        let names: Vec<&str> = backends.iter().map(|b| b.name()).collect();
        assert!(names.contains(&"ollama"));
        assert!(names.contains(&"gemini"));

        // No filter returns all available backends
        let backends = super::get_backends(&config, None).unwrap();
        assert!(!backends.is_empty());
    }

    #[tokio::test]
    async fn test_get_backends_no_available_bails() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let mut config = Config::default();
        config.backends.clear();
        // Add a backend that will fail health check
        config.backends.insert(
            "gemini".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                command: Some("nonexistent-binary-that-NOT-exists".to_string()),
                ..Default::default()
            },
        );

        // Warmup marks it unavailable
        Engine::warmup_backends(&config).await.unwrap();
        assert!(!Engine::is_backend_available(&key_from(&config, "gemini")));

        // get_backends should bail since no backends are available
        let result = super::get_backends(&config, None);
        assert!(
            result.is_err(),
            "Expected get_backends to return error when no backends available"
        );
        // Verify the error message mentions "No backends available"
        match result {
            Err(e) => {
                let msg = format!("{}", e);
                assert!(
                    msg.contains("No backends available"),
                    "Expected 'No backends available' error, got: {}",
                    msg
                );
            }
            Ok(_) => unreachable!(),
        }
    }

    #[tokio::test]
    async fn test_unified_cache_populated_by_create_backend() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        // Call create_backend which should populate BACKEND_CACHE
        let mut config = Config::default();
        config.backends.clear();
        config.backends.insert(
            "ollama".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                ..Default::default()
            },
        );
        let retry_policy =
            get_retry_policy(config.backends.get("ollama").unwrap(), &config.defaults);
        let _backend = create_backend(
            "ollama",
            config.backends.get("ollama").unwrap(),
            retry_policy,
        )
        .unwrap();

        // BACKEND_CACHE should have the backend with no health probed yet (None);
        // create_backend deliberately leaves health unset so warmup can detect entries
        // that still need to be probed.
        let cache = get_backend_cache();
        let lock = cache.read().expect("lock poisoned");
        let entry = lock
            .get(&key_from(&config, "ollama"))
            .expect("ollama should be in BACKEND_CACHE");
        assert!(
            entry.health.is_none(),
            "create_backend should leave health unprobed (None) so warmup will probe it"
        );
        assert_eq!(entry.backend.name(), "ollama");

        // Verify health status round-trips through the unified cache via set_mock_health
        drop(lock);
        clear_health_cache();
        set_mock_health(&key_from(&config, "ollama"), HealthStatus::new_available());
        assert!(Engine::is_backend_available(&key_from(&config, "ollama")));

        set_mock_health(
            &key_from(&config, "ollama"),
            HealthStatus::new_unavailable(),
        );
        assert!(!Engine::is_backend_available(&key_from(&config, "ollama")));

        // Repeated set_mock_health for one name replaces rather than accumulates.
        let lock = cache.read().expect("lock poisoned");
        assert!(lock.contains_key(&key_from(&config, "ollama")));
    }

    #[tokio::test]
    async fn test_warmup_default_config() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        // Use the full default config which has codex, gemini, claude, ollama
        let config = Config::default();

        // Warmup with the full default config
        Engine::warmup_backends(&config).await.unwrap();

        // At minimum, ollama is probed (it's always enabled and present)
        assert_probed(&key_from(&config, "ollama"));

        // get_backends only returns backends the cache reports as available, so
        // pin ollama to keep this independent of what is running here.
        set_mock_health(&key_from(&config, "ollama"), HealthStatus::new_available());

        // get_backends should return at least 1 backend
        let backends = super::get_backends(&config, None).unwrap();
        assert!(
            !backends.is_empty(),
            "Expected at least one available backend"
        );

        // Verify the health cache contains entries for all enabled backends
        let cache = get_backend_cache();
        let lock = cache.read().expect("backend cache lock poisoned");
        for (name, cfg) in &config.backends {
            if cfg.enabled {
                assert!(
                    lock.contains_key(&BackendKey::new(
                        name,
                        cfg,
                        &get_retry_policy(cfg, &config.defaults)
                    )),
                    "Enabled backend '{}' should be in health cache after warmup",
                    name
                );
            }
        }
    }

    #[tokio::test]
    async fn test_warmup_mixed_precached_and_new_backends() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let mut config = Config::default();
        config.backends.clear();
        // ollama is NOT in unified cache → needs health check
        config.backends.insert(
            "ollama".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                ..Default::default()
            },
        );
        // gemini is in unified cache already → skip by warmup
        config.backends.insert(
            "gemini".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                command: Some("echo".to_string()),
                args: vec!["hello".to_string()],
                ..Default::default()
            },
        );

        // Pre-populate unified cache with gemini (already available) so warmup
        // skips re-checking it. Seeded only once the config is final: the key
        // must be the one warmup will derive from *this* gemini config, not from
        // the default that `Config::default()` started with, or warmup files its
        // probe under a different key and the skip never happens.
        set_mock_health(&key_from(&config, "gemini"), HealthStatus::new_available());

        // Before warmup: gemini is available (mock), ollama is not
        assert!(Engine::is_backend_available(&key_from(&config, "gemini")));
        assert!(!Engine::is_backend_available(&key_from(&config, "ollama")));

        // Warmup should skip gemini (already cached) and health-check ollama
        Engine::warmup_backends(&config).await.unwrap();

        // After warmup: ollama has been probed, gemini is untouched
        assert_probed(&key_from(&config, "ollama"));
        assert!(
            Engine::is_backend_available(&key_from(&config, "gemini")),
            "gemini should still be available (was pre-cached)"
        );

        // Verify warmup didn't re-check gemini
        let cache = get_backend_cache();
        let lock = cache.read().expect("locked");
        assert!(
            lock.contains_key(&key_from(&config, "ollama")),
            "ollama should be cached"
        );
        assert!(
            lock.contains_key(&key_from(&config, "gemini")),
            "gemini should still be cached"
        );
    }

    #[tokio::test]
    async fn test_set_mock_health_overwrites_existing() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        // Set initial health and verify
        set_mock_health(&BackendKey::for_test("test"), HealthStatus::new_available());
        assert!(Engine::is_backend_available(&BackendKey::for_test("test")));

        // Overwrite with unavailable and verify
        set_mock_health(
            &BackendKey::for_test("test"),
            HealthStatus::new_unavailable(),
        );
        assert!(!Engine::is_backend_available(&BackendKey::for_test("test")));

        // Overwrite back to available and verify
        set_mock_health(&BackendKey::for_test("test"), HealthStatus::new_available());
        assert!(Engine::is_backend_available(&BackendKey::for_test("test")));

        // Overwrites replace the "test" entry rather than accumulating under it.
        let cache = get_backend_cache();
        let lock = cache.read().expect("locked");
        assert!(
            lock.contains_key(&BackendKey::for_test("test")),
            "Expected the test entry to survive"
        );
    }

    #[tokio::test]
    async fn test_warmup_batch_writes_all_results() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let mut config = Config::default();
        config.backends.clear();
        // Add a backend that will succeed health check (ollama)
        config.backends.insert(
            "ollama".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                ..Default::default()
            },
        );
        // Add a backend that will fail health check (nonexistent command)
        config.backends.insert(
            "gemini".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                command: Some("nonexistent-health-binary".to_string()),
                args: vec!["check".to_string()],
                ..Default::default()
            },
        );

        Engine::warmup_backends(&config).await.unwrap();

        // Both should be in the cache
        let cache = get_backend_cache();
        let lock = cache.read().expect("locked");
        assert!(
            lock.contains_key(&key_from(&config, "ollama")),
            "ollama should be cached"
        );
        assert!(
            lock.contains_key(&key_from(&config, "gemini")),
            "gemini should be cached"
        );

        // ollama should be probed and recorded, whatever the verdict
        assert!(
            lock.get(&key_from(&config, "ollama"))
                .map(|s| s.health.is_some())
                .unwrap_or(false),
            "ollama should have been probed and recorded"
        );

        // gemini should be probed and unavailable (health check failed).
        // Some(unavailable) and None must be distinguished here — None would mean warmup
        // never wrote a result, which is the bug Option<HealthStatus> exists to prevent.
        let gemini_health = lock
            .get(&key_from(&config, "gemini"))
            .and_then(|s| s.health.as_ref())
            .expect("gemini should have been probed and recorded as unavailable");
        assert!(!gemini_health.available, "gemini should be unavailable");
    }

    #[test]
    fn test_backend_error_unavailable_format() {
        let err = BackendError::Unavailable {
            message: "test backend not found".to_string(),
        };
        let display = format!("{}", err);
        assert_eq!(display, "unavailable: test backend not found");

        // Verify it's NOT retryable
        assert!(!err.is_retryable());

        // Verify Timeout IS retryable
        let timeout = BackendError::Timeout {
            message: "timeout".to_string(),
            elapsed_ms: 5000,
        };
        assert!(timeout.is_retryable());
        let display = format!("{}", timeout);
        assert_eq!(display, "timeout: timeout");

        // Verify Network IS retryable
        let network = BackendError::Network {
            message: "connection refused".to_string(),
        };
        assert!(network.is_retryable());

        // Verify Config is NOT retryable
        let config_err = BackendError::Config {
            message: "bad config".to_string(),
        };
        assert!(!config_err.is_retryable());
    }

    #[tokio::test]
    async fn test_retry_wrapper_delegates_health_check() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        // Create a backend with retry and verify health_check still works
        let inner = Arc::new(
            OllamaBackend::new(&BackendConfig {
                enabled: true,
                ..Default::default()
            })
            .unwrap(),
        );
        let retry_policy = RetryPolicy {
            max_retries: 3,
            base_delay: std::time::Duration::from_millis(10),
            max_delay: std::time::Duration::from_millis(100),
        };
        let wrapped = RetryExecutor::new(inner.clone(), retry_policy);

        // RetryWrapper's health_check should delegate to inner
        let _status = wrapped.health_check().await.unwrap();

        // Verify is_available() also delegates (cache-only at this point)
        assert_eq!(wrapped.is_available(), inner.is_available());
    }

    #[tokio::test]
    async fn test_ttl_parser_valid() {
        let (ttl, warn) = super::parse_health_cache_ttl(Some("10s"));
        assert_eq!(ttl, Duration::from_secs(10));
        assert!(warn.is_none());

        let (ttl, warn) = super::parse_health_cache_ttl(Some("5m"));
        assert_eq!(ttl, Duration::from_secs(5 * 60));
        assert!(warn.is_none());

        let (ttl, warn) = super::parse_health_cache_ttl(Some("1h"));
        assert_eq!(ttl, Duration::from_secs(60 * 60));
        assert!(warn.is_none());

        let (ttl, warn) = super::parse_health_cache_ttl(None);
        assert_eq!(ttl, DEFAULT_HEALTH_CACHE_TTL);
        assert!(warn.is_none());

        let (ttl, warn) = super::parse_health_cache_ttl(Some(""));
        assert_eq!(ttl, DEFAULT_HEALTH_CACHE_TTL);
        assert!(warn.is_none());
    }

    #[tokio::test]
    async fn test_ttl_parser_invalid_fallback() {
        let (ttl, warn) = super::parse_health_cache_ttl(Some("banana"));
        assert_eq!(ttl, DEFAULT_HEALTH_CACHE_TTL);
        assert!(warn.is_some());
        assert!(warn.unwrap().contains("banana"));

        let (ttl, warn) = super::parse_health_cache_ttl(Some("3600"));
        assert_eq!(ttl, DEFAULT_HEALTH_CACHE_TTL);
        assert!(warn.is_some());

        let (ttl, warn) = super::parse_health_cache_ttl(Some(""));
        assert_eq!(ttl, DEFAULT_HEALTH_CACHE_TTL);
        assert!(warn.is_none());
    }

    #[tokio::test]
    async fn test_is_backend_available_expired() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();
        set_mock_health(&BackendKey::for_test("test"), HealthStatus::new_available());
        assert!(Engine::is_backend_available(&BackendKey::for_test("test")));

        // Backdate checked_at so the entry is stale
        {
            let cache = get_backend_cache();
            let mut lock = cache.write().expect("lock poisoned");
            let entry = lock.get_mut(&BackendKey::for_test("test")).unwrap();
            entry.checked_at =
                Some(Instant::now() - DEFAULT_HEALTH_CACHE_TTL - Duration::from_secs(1));
        }
        assert!(
            !Engine::is_backend_available(&BackendKey::for_test("test")),
            "stale entry should be treated as unavailable"
        );
    }

    #[tokio::test]
    async fn test_warmup_reprobes_stale() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let mut config = Config::default();
        config.backends.clear();
        config.backends.insert(
            "ollama".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                ..Default::default()
            },
        );

        // Insert the real OllamaBackend into cache (health & checked_at are None initially).
        // The retry policy must be derived the same way `key_from` derives it,
        // or the entry lands under a different key than the assertions read.
        let retry_policy = get_retry_policy(&config.backends["ollama"], &config.defaults);
        let _ = create_backend("ollama", &config.backends["ollama"], retry_policy).unwrap();

        // Manually mark it available but backdate checked_at so it's stale
        {
            let cache = get_backend_cache();
            let mut lock = cache.write().expect("lock poisoned");
            let entry = lock.get_mut(&key_from(&config, "ollama")).unwrap();
            entry.health = Some(HealthStatus::new_available());
            entry.checked_at =
                Some(Instant::now() - DEFAULT_HEALTH_CACHE_TTL - Duration::from_secs(1));
        }

        assert!(
            !Engine::is_backend_available(&key_from(&config, "ollama")),
            "pre-condition: ollama should appear stale"
        );

        // Warmup should re-probe the stale entry using the real backend
        Engine::warmup_backends(&config).await.unwrap();

        // After re-probe, the entry is fresh again and carries a recorded result
        assert_probed(&key_from(&config, "ollama"));
    }

    // ── unambiguous_cached_health (CLO-653) ──

    /// With one configuration cached, the helper answers - this is the CLI case
    /// and the behaviour `workflow.rs` relied on before the cache was rekeyed.
    #[tokio::test]
    async fn unambiguous_health_answers_for_a_single_config() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        let cfg = crate::config::BackendConfig {
            enabled: true,
            command: Some("http://one.invalid:11434".to_string()),
            ..Default::default()
        };
        let key = BackendKey::new("ollama", &cfg, &RetryPolicy::default());
        set_mock_health(&key, HealthStatus::new_available());

        let health = unambiguous_cached_health("ollama").expect("one config must answer");
        assert!(health.available);

        clear_health_cache();
    }

    /// With two configurations of one name cached, the helper refuses to answer.
    ///
    /// Picking would let `HashMap` iteration order decide a hard
    /// `WorkflowError::UnknownModel`, so ambiguity must fail open rather than
    /// guess. Seeded with opposite health and asserted over many rounds, since a
    /// single round could pass by luck under either behaviour.
    #[tokio::test]
    async fn unambiguous_health_refuses_when_two_configs_are_cached() {
        let _guard = acquire_test_lock().await;

        for round in 0..64 {
            clear_health_cache();

            let healthy = crate::config::BackendConfig {
                enabled: true,
                command: Some("http://healthy.invalid:11434".to_string()),
                ..Default::default()
            };
            let sick = crate::config::BackendConfig {
                enabled: true,
                command: Some("http://sick.invalid:11434".to_string()),
                ..Default::default()
            };

            set_mock_health(
                &BackendKey::new("ollama", &healthy, &RetryPolicy::default()),
                HealthStatus::new_available(),
            );
            set_mock_health(
                &BackendKey::new("ollama", &sick, &RetryPolicy::default()),
                HealthStatus::new_unavailable(),
            );

            assert!(
                unambiguous_cached_health("ollama").is_none(),
                "round {round}: answered for an ambiguous name instead of refusing"
            );
        }

        clear_health_cache();
    }

    /// An unknown name answers `None`, same as before.
    #[tokio::test]
    async fn unambiguous_health_is_none_for_an_uncached_name() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        assert!(unambiguous_cached_health("nothing-here").is_none());

        clear_health_cache();
    }

    /// Distinct `api_key_env` *names* yield distinct cache identities.
    ///
    /// This is the workaround `BackendKey`'s documentation offers a host that
    /// needs per-tenant credential isolation, so it needs to actually hold. The
    /// value behind the variable is deliberately not covered: `ClaudeBackend`
    /// reads it via `env::var` at construction, and mutating process environment
    /// from a test that runs in parallel with 500 others is a race, not a test.
    /// The bound that identical config plus differing credentials share an
    /// instance is documented rather than asserted for that reason.
    #[test]
    fn distinct_api_key_env_names_are_distinct_identities() {
        let tenant_a = crate::config::BackendConfig {
            enabled: true,
            api_key_env: Some("TENANT_A_ANTHROPIC_KEY".to_string()),
            ..Default::default()
        };
        let tenant_b = crate::config::BackendConfig {
            enabled: true,
            api_key_env: Some("TENANT_B_ANTHROPIC_KEY".to_string()),
            ..Default::default()
        };

        assert_ne!(
            BackendKey::new("claude", &tenant_a, &RetryPolicy::default()),
            BackendKey::new("claude", &tenant_b, &RetryPolicy::default()),
            "per-tenant api_key_env names must not collide, or the documented \
             isolation workaround does not work"
        );
    }

    /// Warmup's write-back must land even when the cache is cleared *while the
    /// probe is in flight* — after `create_backend` populated the entry and
    /// before the result comes back.
    ///
    /// The clear is synchronised on the probe actually arriving at a local
    /// server rather than on a sleep, so the window is real and the test is not
    /// timing-dependent. An earlier version cleared before calling
    /// `warmup_backends`, which then re-ran `create_backend` itself — so the
    /// clear never fell inside the window at all and the test proved only that
    /// the write-back key matches the read key.
    ///
    /// The unconditional `insert` in the write-back is what makes this hold, and
    /// it stays unconditional after CLO-653 precisely because it carries a
    /// completed probe: overwriting there improves an entry rather than erasing
    /// one, which is the opposite of the situation in `create_backend`.
    #[tokio::test]
    async fn warmup_writeback_survives_a_clear_during_the_probe() {
        let _guard = acquire_test_lock().await;
        clear_health_cache();

        // A listener that accepts, signals, then waits before answering. The
        // probe is provably in flight for as long as we hold the release.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let (arrived_tx, arrived_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let _ = arrived_tx.send(());
            let _ = release_rx.await;
            // Any answer will do: warmup writes back whatever the probe decided.
            let body = "{}";
            let response = format!(
                "HTTP/1.1 500 Server Error\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            use tokio::io::AsyncWriteExt;
            let _ = stream.write_all(response.as_bytes()).await;
        });

        let mut config = Config::default();
        config.backends.clear();
        config.backends.insert(
            "ollama".to_string(),
            crate::config::BackendConfig {
                enabled: true,
                command: Some(format!("http://{addr}")),
                ..Default::default()
            },
        );
        let key = key_from(&config, "ollama");

        let warmup_config = config.clone();
        let warmup = tokio::spawn(async move { Engine::warmup_backends(&warmup_config).await });

        // The probe has reached the server, so create_backend has already run and
        // filed its entry. Wipe the cache from underneath it.
        arrived_rx.await.expect("probe should reach the server");
        clear_health_cache();
        let _ = release_tx.send(());

        warmup.await.expect("join warmup").expect("warmup");

        let cache = get_backend_cache();
        let lock = cache.read().expect("backend cache lock poisoned");
        let entry = lock
            .get(&key)
            .expect("the probe should have landed despite the mid-flight clear");
        assert!(
            entry.health.is_some(),
            "write-back was dropped after the cache was cleared mid-probe"
        );

        drop(lock);
        clear_health_cache();
    }
}

/// A fake `claude` binary that records the flags of every query.
#[cfg(test)]
pub(crate) mod mock_claude {
    use crate::config::Config;

    /// The running mock. Keep it alive for the whole test: it holds the lock
    /// that stops other tests from clearing the health cache.
    pub(crate) struct Mock {
        log: tempfile::TempDir,
        _bin: tempfile::TempPath,
        _guard: super::TestLockGuard,
    }

    impl Mock {
        /// The `--tools` value of each recorded query, in call order.
        pub(crate) fn tools_seen(&self) -> Vec<String> {
            std::fs::read_to_string(self.log.path().join("argv.log"))
                .unwrap_or_default()
                .lines()
                .map(|line| {
                    line.split_once("<--tools><")
                        .and_then(|(_, rest)| rest.split_once('>'))
                        .map_or_else(|| "absent".to_string(), |(value, _)| value.to_string())
                })
                .collect()
        }
    }

    /// Returns the mock and a config whose only backend is that mock, already
    /// warmed up so that steps see it as available.
    pub(crate) async fn config() -> (Mock, Config) {
        let guard = super::acquire_test_lock().await;
        let log = tempfile::tempdir().expect("tempdir");
        let script = format!(
            r#"#!/bin/sh
case "$1" in
  --version) echo "1.0.0"; exit 0 ;;
  --help) echo "--output-format json"; exit 0 ;;
esac
line=""
for a in "$@"; do [ "$a" = "--" ] && break; line="$line<$a>"; done
printf '%s\n' "$line" >> '{}'
printf 'AGENT: one | do it\n'
"#,
            log.path().join("argv.log").display()
        );
        let bin = super::write_exec_script(script.as_bytes());
        let mut config = Config::default();
        config.backends.retain(|name, _| name == "claude");
        config.backends.get_mut("claude").unwrap().command =
            Some(bin.to_string_lossy().into_owned());
        super::Engine::warmup_backends(&config)
            .await
            .expect("warmup");
        let mock = Mock {
            log,
            _bin: bin,
            _guard: guard,
        };
        (mock, config)
    }
}
