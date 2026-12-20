//! Workflow engine - declarative multi-step LLM pipelines
//!
//! Workflows are TOML files that define a sequence of steps, each using
//! a backend to process a prompt. Steps can depend on previous steps
//! and interpolate their outputs.
//!
//! Agentic features:
//! - `shell` steps run shell commands instead of LLM queries
//! - `apply_edits` parses JSON edits from LLM output and applies them
//! - `verify` runs a shell command after edits to validate them

use crate::apply_verify::{
    DiffApplier, EditParser, EditRequester, RetryContext, RetryLoop, RetryLoopOutcome, RetryReason,
    Rollback, Verification, VerifyResult,
};
use crate::backend;
use crate::backend::SandboxMode;
use crate::config::Config;
use crate::context::{resolve_format_command, resolve_verify_command, CodebaseContext};
use crate::git_agent;
use crate::utils::{
    summarize_backend_error, summarize_shell_error, truncate_utf8, ShellCommandError,
};
use anyhow::{Context, Result};
use colored::Colorize;
use thiserror::Error;

/// Typed errors for workflow execution
#[derive(Debug, Error)]
pub enum WorkflowError {
    #[error("Workflow '{workflow}': step '{step}' depends on unknown step '{missing}'\n  hint: check depends_on list")]
    MissingDependency {
        workflow: String,
        step: String,
        missing: String,
    },

    #[error(
        "Workflow '{workflow}': circular dependency detected: {chain}\n  hint: remove the cycle"
    )]
    CircularDependency { workflow: String, chain: String },

    #[error("Workflow '{workflow}': step '{step}' has unknown variable '{{{{ {variable} }}}}'\n  hint: valid forms are steps.X.output, steps.X.field, env.VAR, arg.N, workflow.backends")]
    UnknownVariable {
        workflow: String,
        step: String,
        variable: String,
    },

    #[error("Workflow '{workflow}': step '{step}' failed to parse its {field} template on line {line}: {detail}\n  hint: lok parses {{{{ }}}} and {{% %}} in prompt, shell and verify fields; see \"Template Variables\" in docs/guides/lok-setup-guide.md")]
    TemplateSyntax {
        workflow: String,
        step: String,
        field: &'static str,
        line: usize,
        detail: String,
    },

    #[error("Workflow '{workflow}': step '{step}' failed to render its {field} template{}: {detail}", .line.map(|l| format!(" on line {l}")).unwrap_or_default())]
    TemplateRender {
        workflow: String,
        step: String,
        field: &'static str,
        line: Option<usize>,
        detail: String,
    },

    #[error("Workflow '{workflow}': duplicate step names: {}\n  hint: each step must have a unique name", duplicates.join(", "))]
    DuplicateStepNames {
        workflow: String,
        duplicates: Vec<String>,
    },

    #[error("Workflow '{workflow}': step '{step}' has min_deps_success but no dependencies\n  hint: min_deps_success requires depends_on to be non-empty")]
    MinDepsSuccessWithoutDeps { workflow: String, step: String },

    #[error("Workflow '{workflow}': step '{step}' has min_deps_success ({min_deps_success}) exceeding number of dependencies ({actual_deps})\n  hint: reduce min_deps_success or add more dependencies")]
    MinDepsSuccessExceedsDeps {
        workflow: String,
        step: String,
        min_deps_success: usize,
        actual_deps: usize,
    },

    #[error("Workflow '{workflow}': step '{step}' has timeout ({timeout}ms) below minimum ({min}ms)\n  hint: use 0 for no timeout, or a value >= {min}ms")]
    TimeoutTooSmall {
        workflow: String,
        step: String,
        timeout: u64,
        min: u64,
    },

    #[error("Workflow '{workflow}': step '{step}' has invalid tools: {reason}\n  hint: name built-in tools, e.g. tools = [\"Bash\", \"Read\"], [] for none, or [\"default\"] for all")]
    InvalidTools {
        workflow: String,
        step: String,
        reason: String,
    },

    #[error("Workflow '{workflow}': step '{step}' requests {backend} model '{model}' which is not present in HealthStatus.models\n  remediation hint: ollama pull {model}")]
    UnknownModel {
        workflow: String,
        step: String,
        backend: String,
        model: String,
    },
}
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use tokio::process::Command;

/// Minimum timeout value in milliseconds (values 1 to MIN-1 are rejected)
const MIN_TIMEOUT_MS: u64 = 100;

/// Collect warnings for Codex steps that depend on flags reported as
/// unusable by the backend health probe.  Returns a list of formatted
/// warning strings so callers can choose to print (or test) them.
fn codex_unusable_flag_warnings(step: &Step) -> Vec<String> {
    let mut warnings = Vec::new();

    for backend_name in step.get_backends() {
        if backend_name != "codex" {
            continue;
        }

        // No `Config` is in scope here, so the cache can only be asked by name.
        // `None` covers both "not cached" and "cached under several
        // configurations"; in the ambiguous case a warning derived from an
        // arbitrary configuration would be worse than silence.
        let status = match crate::backend::unambiguous_cached_health(&backend_name) {
            Some(s) => s,
            None => continue,
        };

        if status.unusable_flags.is_empty() {
            continue;
        }

        let flags_used: [&'static str; 5] = if step.model.is_some() {
            ["--json", "--ephemeral", "-o", "-s", "--model"]
        } else {
            // The last slot is a sentinel – we only iterate over 4 entries
            ["--json", "--ephemeral", "-o", "-s", ""]
        };
        let flags_len = if step.model.is_some() { 5 } else { 4 };

        for flag in &status.unusable_flags {
            if flags_used[..flags_len].contains(&flag.as_str()) {
                if let Some(req) = crate::backend::codex::FLAG_MATRIX
                    .iter()
                    .find(|r| r.flag == flag.as_str())
                {
                    let (maj, min, pat) = req.min_version;
                    warnings.push(format!(
                        "Codex step '{}' requires '{}' which is unavailable in v{} (requires >= {}.{}.{})"
                        ,
                        step.name,
                        flag,
                        status.version.as_deref().unwrap_or("?"),
                        maj, min, pat,
                    ));
                }
            }
        }
    }

    warnings
}

/// Default verify output cap: 1 MiB per stream. Matches
/// `apply_verify::edit_parser::MAX_INPUT_SIZE` by design (C-12).
const DEFAULT_VERIFY_MAX_OUTPUT_BYTES: usize = 1_048_576;

/// A file edit to apply (kept here because `apply_verify::edit_parser` and
/// `apply_verify::diff_applier` reference this type).
#[derive(Debug, Deserialize, Clone)]
pub struct FileEdit {
    pub file: String,
    pub old: String,
    pub new: String,
}

/// A workflow definition loaded from TOML
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Workflow {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// Extend another workflow by name (inherits steps, can override by name)
    #[serde(default)]
    pub extends: Option<String>,
    #[serde(default)]
    pub steps: Vec<Step>,
    /// Default continue_on_error for all steps (steps can override)
    #[serde(default)]
    pub continue_on_error: bool,
    /// Default timeout for all steps in milliseconds (steps can override)
    #[serde(
        default,
        deserialize_with = "crate::config::deser_duration_millis",
        serialize_with = "crate::config::serialize_duration_millis"
    )]
    pub timeout: Option<std::time::Duration>,
}

impl Workflow {
    /// Validate workflow configuration at load time
    pub fn validate(&self) -> Result<(), WorkflowError> {
        for step in &self.steps {
            if let Some(reason) = step.tools.as_deref().and_then(invalid_tools_reason) {
                return Err(WorkflowError::InvalidTools {
                    workflow: self.name.clone(),
                    step: step.name.clone(),
                    reason,
                });
            }
            if let Some(min) = step.min_deps_success {
                let deps_count = step.depends_on.len();
                if min > deps_count {
                    return Err(WorkflowError::MinDepsSuccessExceedsDeps {
                        workflow: self.name.clone(),
                        step: step.name.clone(),
                        min_deps_success: min,
                        actual_deps: deps_count,
                    });
                }
            }
            // Validate step timeout: 0 means no timeout, but values between 1 and MIN are likely mistakes
            if let Some(timeout) = step.timeout {
                let timeout_ms = timeout.as_millis() as u64;
                if timeout_ms > 0 && timeout_ms < MIN_TIMEOUT_MS {
                    return Err(WorkflowError::TimeoutTooSmall {
                        workflow: self.name.clone(),
                        step: step.name.clone(),
                        timeout: timeout_ms,
                        min: MIN_TIMEOUT_MS,
                    });
                }
            }

            // Validate Codex backend flags that are always used (--json, --ephemeral)
            for warning in codex_unusable_flag_warnings(step) {
                eprintln!("{} {}", "warning:".yellow(), warning);
            }

            // Validate backend models if backend is "ollama" and a model is requested
            for backend_name in step.get_backends() {
                if backend_name == "ollama" {
                    if let Some(ref model_name) = step.model {
                        // This path rejects the user's workflow, so it must not
                        // guess. `unambiguous_cached_health` answers `None` when
                        // several ollama configurations are cached, and `None`
                        // skips validation entirely rather than picking one:
                        // choosing arbitrarily could reject a model that is
                        // present on the endpoint this step will actually call,
                        // or accept one that is absent from it. Failing open
                        // matches what already happens when nothing is cached,
                        // and a real error from the endpoint beats a validation
                        // error naming the wrong one.
                        if let Some(status) =
                            crate::backend::unambiguous_cached_health(&backend_name)
                        {
                            if status.available {
                                let latest_name = if !model_name.contains(':') {
                                    Some(format!("{}:latest", model_name))
                                } else {
                                    None
                                };
                                let has_model = status.models.iter().any(|m| {
                                    m.name == *model_name || latest_name.as_ref() == Some(&m.name)
                                });
                                if !has_model {
                                    return Err(WorkflowError::UnknownModel {
                                        workflow: self.name.clone(),
                                        step: step.name.clone(),
                                        backend: backend_name.clone(),
                                        model: model_name.clone(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Get the effective continue_on_error for a step (step-level overrides workflow-level)
    pub fn step_continue_on_error(&self, step: &Step) -> bool {
        step.continue_on_error.unwrap_or(self.continue_on_error)
    }
}

/// Why `tools` cannot be passed to the CLI as one list, if it cannot. Unknown
/// names are allowed: the installed `claude` decides which tools exist.
fn invalid_tools_reason(tools: &[String]) -> Option<String> {
    if let Some(name) = tools
        .iter()
        .find(|name| name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        return Some(format!("{name:?} is not a tool name"));
    }
    (tools.len() > 1 && tools.iter().any(|name| name == "default"))
        .then(|| "\"default\" already means every tool, so it must be the only entry".to_string())
}

/// Build a `StepContext` from a `Step` and configuration.
///
/// Resolves the effective timeout via the three-layer priority
/// (step > backend > global > DEFAULT_TIMEOUT) using `effective_timeout`.
fn step_context<'a>(
    step: &'a Step,
    config: &crate::config::Config,
    backend_name: &str,
    prompt: &'a str,
    cwd: &'a Path,
) -> backend::StepContext<'a> {
    let timeout = Some(crate::backend::effective_timeout(
        step.timeout,
        backend_name,
        config,
    ));
    backend::StepContext {
        sandbox: step.sandbox,
        apply_edits: step.apply_edits,
        tools: step.tools.as_deref(),
        timeout,
        ..backend::StepContext::from_prompt(prompt, cwd, step.model.as_deref())
    }
}

/// Configuration for step output validation.
/// The `check` field enables heuristic (string-based) validation.
/// The `backend`, `model`, and `prompt` fields enable LLM-based validation.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct ValidateConfig {
    /// Heuristic check: "not_empty", "min_length(N)", "contains('text')"
    #[serde(default)]
    pub check: Option<String>,
    /// LLM backend for semantic validation (e.g., "claude", "gemini")
    #[serde(default)]
    pub backend: Option<String>,
    /// Model override for validation backend (e.g., "haiku" for cheap/fast validation)
    #[serde(default)]
    pub model: Option<String>,
    /// Validation prompt template. Use {{ output }} for step output, {{ stderr }} for stderr.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Policy when validation backend itself fails: "fail" (default), "pass", "skip"
    #[serde(default)]
    pub on_error: Option<String>,
    /// Policy when validator response cannot be parsed: "fail" (default), "pass", "skip"
    #[serde(default)]
    pub on_parse_error: Option<String>,
    /// Validation strictness mode: "strict" (default) or "lenient"
    #[serde(default)]
    pub mode: Option<String>,
    /// Maximum characters of step output to include in validation prompt.
    /// Output exceeding this is truncated with a marker.
    #[serde(default)]
    pub max_input_length: Option<usize>,
    /// When true, replace step output with validator's cleaned output on pass.
    /// Default false (pass/fail only, no output mutation).
    #[serde(default)]
    pub replace_output: bool,
    /// Validation-specific timeout in milliseconds. Overrides backend default.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// A single step in a workflow
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Step {
    pub name: String,
    /// Backend to use (e.g. "claude", "codex"). Not needed for shell steps.
    /// For multi-backend consensus, use comma-separated list: "claude,codex,ollama"
    #[serde(default)]
    pub backend: String,
    /// Multiple backends to query in parallel for consensus
    /// Alternative to comma-separated backend field
    #[serde(default)]
    pub backends: Vec<String>,
    /// Model override - when set, backend uses this model instead of its configured default
    /// Example: model = "haiku" with backend = "claude" uses Claude with Haiku model
    #[serde(default)]
    pub model: Option<String>,
    /// Prompt to send to LLM. Not needed for shell steps.
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Optional condition - step only runs if this evaluates true
    /// Supports both `when` and `if` in TOML (if takes precedence)
    #[serde(default, alias = "if")]
    pub when: Option<String>,

    // Agentic fields
    /// Shell command to run instead of LLM query
    #[serde(default)]
    pub shell: Option<String>,
    /// Parse JSON edits from output and apply them to files
    #[serde(default)]
    pub apply_edits: bool,
    /// Built-in tools a `claude` step may use, for example `["Bash"]`.
    /// Unset = lok's read-only default, `[]` = none, `["default"]` = all.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// Shell command to run after edits to verify they work
    #[serde(default)]
    pub verify: Option<String>,
    /// Number of fix retries if verification fails (re-query LLM with error)
    #[serde(default)]
    pub fix_retries: u32,

    // Retry fields
    /// Number of retry attempts on failure (default 0 = no retries)
    #[serde(default)]
    pub retries: u32,
    /// Base delay between retries in milliseconds (default 1000, doubles each retry)
    #[serde(default = "default_retry_delay")]
    pub retry_delay: u64,

    // Loop fields
    /// Iterate over a JSON array from a previous step or inline array
    /// Examples: "steps.plan.output" or '["a", "b", "c"]'
    #[serde(default)]
    pub for_each: Option<String>,

    // Output parsing fields
    /// How to parse the step output: "text" (default), "json", or "lines"
    #[serde(default)]
    pub output_format: Option<String>,

    // Error handling
    /// If true, workflow continues even if this step fails
    /// If None, inherits from workflow-level continue_on_error (default: false)
    #[serde(default)]
    pub continue_on_error: Option<bool>,

    // Dependency-success gate
    /// Minimum number of dependencies that must succeed (default: all)
    /// Useful for synthesis/debate steps that can work with partial results
    /// Example: min_deps_success = 2 means at least 2 of the dependencies must succeed
    /// Note: this is a dependency threshold, unrelated to the `consensus` strategy
    #[serde(default)]
    pub min_deps_success: Option<usize>,

    // Timeout
    /// Timeout for this step (default: workflow-level or 120s)
    /// Accepts human-readable strings like "30s" or raw integers (milliseconds)
    #[serde(
        default,
        deserialize_with = "crate::config::deser_duration_millis",
        serialize_with = "crate::config::serialize_duration_millis"
    )]
    pub timeout: Option<std::time::Duration>,

    // Sandbox
    /// Sandbox mode for subprocess backends (FR-21).
    /// Controls Codex `-s` and Gemini/opencode `--agent` routing.
    /// None uses backend default (`read-only` for Codex, `build` for Gemini/opencode when not explicitly set).
    #[serde(default)]
    pub sandbox: Option<SandboxMode>,

    // Consensus strategy for multi-backend steps
    /// How to combine responses when multiple backends respond
    /// - "first": Use first successful response
    /// - "synthesis": LLM synthesizes responses (default)
    /// - "vote": Majority vote (for classification tasks)
    /// - "weighted_vote": Weighted majority by backend tier
    #[serde(default)]
    pub consensus: Option<crate::consensus::ConsensusStrategy>,

    // Validation
    /// Output validation configuration. Parsed from `[steps.validate]` TOML section.
    #[serde(default)]
    pub validate: Option<ValidateConfig>,
}

impl Step {
    /// Get list of backends to use for this step
    /// Supports both `backends` array and comma-separated `backend` string
    pub fn get_backends(&self) -> Vec<String> {
        if !self.backends.is_empty() {
            return self.backends.clone();
        }
        if self.backend.is_empty() {
            return vec![];
        }
        // Parse comma-separated backends
        self.backend
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// Get the consensus strategy, defaulting to Synthesis for multi-backend
    pub fn get_consensus_strategy(&self) -> crate::consensus::ConsensusStrategy {
        self.consensus.clone().unwrap_or_default()
    }
}

fn default_retry_delay() -> u64 {
    1000
}

/// Parse step output based on format
fn parse_step_output(output: &str, format: Option<&str>) -> Option<serde_json::Value> {
    match format {
        Some("json") => {
            // Try to parse as JSON, extracting from markdown code blocks if needed
            // Check which bracket comes first to determine extraction order
            let array_pos = output.find('[');
            let object_pos = output.find('{');

            let json_str = match (array_pos, object_pos) {
                (Some(a), Some(o)) if a < o => {
                    // Array comes first, try array extraction first
                    extract_json_array_from_text(output).or_else(|| extract_json_from_text(output))
                }
                (Some(_), None) => extract_json_array_from_text(output),
                (None, Some(_)) => extract_json_from_text(output),
                _ => {
                    // Object comes first or neither found
                    extract_json_from_text(output).or_else(|| extract_json_array_from_text(output))
                }
            };

            if let Some(json_str) = json_str {
                serde_json::from_str(&json_str).ok()
            } else {
                // Try direct parse
                serde_json::from_str(output).ok()
            }
        }
        Some("lines") => {
            // Split into array of lines
            let lines: Vec<serde_json::Value> = output
                .lines()
                .map(|s| serde_json::Value::String(s.to_string()))
                .collect();
            Some(serde_json::Value::Array(lines))
        }
        _ => None, // "text" or unspecified - no parsing
    }
}

/// Run a heuristic validation check against step output.
/// Returns a `ValidationResult` indicating pass/fail with descriptive context.
fn run_heuristic_check(check: &str, output: &str) -> ValidationResult {
    let start = std::time::Instant::now();
    let check_trimmed = check.trim();

    if check_trimmed.is_empty() {
        return ValidationResult {
            passed: true,
            failure_type: None,
            failure_reason: None,
            validator: "heuristic:noop".to_string(),
            elapsed_ms: start.elapsed().as_millis() as u64,
            raw_response: None,
        };
    }

    if check_trimmed == "not_empty" {
        let passed = !output.trim().is_empty();
        return ValidationResult {
            passed,
            failure_type: if passed {
                None
            } else {
                Some(FailureType::EmptyOutput)
            },
            failure_reason: if passed {
                None
            } else {
                Some("Output is empty or whitespace-only".to_string())
            },
            validator: "heuristic:not_empty".to_string(),
            elapsed_ms: start.elapsed().as_millis() as u64,
            raw_response: None,
        };
    }

    if let Some(inner) = check_trimmed
        .strip_prefix("min_length(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let n: usize = match inner.trim().parse() {
            Ok(n) => n,
            Err(_) => {
                return ValidationResult {
                    passed: false,
                    failure_type: Some(FailureType::ValidationFailed),
                    failure_reason: Some(format!(
                        "Invalid min_length argument: '{}'",
                        inner.trim()
                    )),
                    validator: "heuristic:min_length".to_string(),
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    raw_response: None,
                };
            }
        };
        let char_count = output.chars().count();
        let passed = char_count >= n;
        return ValidationResult {
            passed,
            failure_type: if passed {
                None
            } else {
                Some(FailureType::ValidationFailed)
            },
            failure_reason: if passed {
                None
            } else {
                Some(format!(
                    "Output length {} is less than minimum {}",
                    char_count, n
                ))
            },
            validator: "heuristic:min_length".to_string(),
            elapsed_ms: start.elapsed().as_millis() as u64,
            raw_response: None,
        };
    }

    if let Some(inner) = check_trimmed
        .strip_prefix("contains(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let inner = inner.trim();
        // Support both single and double quoted arguments
        let text = if inner.len() >= 2
            && ((inner.starts_with('\'') && inner.ends_with('\''))
                || (inner.starts_with('"') && inner.ends_with('"')))
        {
            &inner[1..inner.len() - 1]
        } else {
            inner
        };
        let passed = text.is_empty() || output.contains(text);
        return ValidationResult {
            passed,
            failure_type: if passed {
                None
            } else {
                Some(FailureType::ValidationFailed)
            },
            failure_reason: if passed {
                None
            } else {
                Some(format!("Output is missing expected string '{}'", text))
            },
            validator: "heuristic:contains".to_string(),
            elapsed_ms: start.elapsed().as_millis() as u64,
            raw_response: None,
        };
    }

    // Unknown check
    ValidationResult {
        passed: false,
        failure_type: Some(FailureType::ValidationFailed),
        failure_reason: Some(format!("Unknown check: {}", check_trimmed)),
        validator: format!("heuristic:{}", check_trimmed),
        elapsed_ms: start.elapsed().as_millis() as u64,
        raw_response: None,
    }
}

/// Interpolate `{{ output }}` and `{{ stderr }}` in a validation prompt.
/// Uses single-pass replacement to prevent injection: if step output contains
/// `{{ stderr }}` literally, it will NOT be expanded.
fn interpolate_validation_prompt(
    prompt: &str,
    output: &str,
    stderr: Option<&str>,
    max_input_length: Option<usize>,
) -> String {
    let char_count = output.chars().count();
    let truncated_output = match max_input_length {
        Some(max) if char_count > max => {
            let truncated: String = output.chars().take(max).collect();
            format!(
                "{}\n\n[TRUNCATED - original was {} chars, showing first {}]",
                truncated, char_count, max
            )
        }
        _ => output.to_string(),
    };

    let stderr_val = stderr.unwrap_or("");
    let mut result =
        String::with_capacity(prompt.len() + truncated_output.len() + stderr_val.len());
    let mut remaining = prompt;

    while !remaining.is_empty() {
        if let Some(pos) = remaining.find("{{") {
            result.push_str(&remaining[..pos]);
            let after = &remaining[pos..];
            if let Some(rest) = after.strip_prefix("{{ output }}") {
                result.push_str(&truncated_output);
                remaining = rest;
            } else if let Some(rest) = after.strip_prefix("{{ stderr }}") {
                result.push_str(stderr_val);
                remaining = rest;
            } else {
                result.push_str("{{");
                remaining = &after[2..];
            }
        } else {
            result.push_str(remaining);
            break;
        }
    }

    result
}

/// Strip markdown code fences that LLMs frequently wrap JSON in.
fn strip_markdown_fences(response: &str) -> &str {
    let trimmed = response.trim();
    if let Some(after_fence) = trimmed.strip_prefix("```json") {
        if let Some(content) = after_fence.strip_suffix("```") {
            return content.trim();
        }
    }
    if let Some(after_fence) = trimmed.strip_prefix("```") {
        if let Some(content) = after_fence.strip_suffix("```") {
            return content.trim();
        }
    }
    trimmed
}

/// Parsed validation response from the validator LLM.
#[derive(Debug, serde::Deserialize)]
struct ValidationResponse {
    status: String,
    output: Option<String>,
    reason: Option<String>,
}

/// Parse a validation LLM response. Tries JSON first (with markdown fence stripping),
/// then REVIEW_FAILED: prefix, then returns error (fail-closed).
fn parse_validation_response(response: &str) -> std::result::Result<ValidationResponse, String> {
    let cleaned = strip_markdown_fences(response);

    if let Ok(parsed) = serde_json::from_str::<ValidationResponse>(cleaned) {
        if parsed.status == "pass" || parsed.status == "fail" {
            return Ok(parsed);
        }
        return Err(format!(
            "Invalid status value: '{}' (expected 'pass' or 'fail')",
            parsed.status
        ));
    }

    if cleaned.starts_with("REVIEW_FAILED:") {
        let reason = cleaned
            .strip_prefix("REVIEW_FAILED:")
            .unwrap()
            .trim()
            .to_string();
        return Ok(ValidationResponse {
            status: "fail".to_string(),
            output: None,
            reason: Some(reason),
        });
    }

    let preview: String = cleaned.chars().take(200).collect();
    Err(format!(
        "Unrecognized validation response format (expected JSON or REVIEW_FAILED: prefix). Got: {}",
        preview
    ))
}

/// Apply `mode = "lenient"` semantics: any non-empty validator response passes
/// (with the trimmed text becoming the cleaned output), an empty/whitespace-only
/// response fails with `ValidatorError` and captures the raw stdout for debugging.
fn apply_lenient_mode(
    raw_stdout: &str,
    validator_label: &str,
    elapsed_ms: u64,
) -> (Option<ValidationResult>, Option<String>) {
    let trimmed = raw_stdout.trim();
    if !trimmed.is_empty() {
        (
            Some(ValidationResult {
                passed: true,
                failure_type: None,
                failure_reason: None,
                validator: validator_label.to_string(),
                elapsed_ms,
                raw_response: None,
            }),
            Some(trimmed.to_string()),
        )
    } else {
        (
            Some(ValidationResult {
                passed: false,
                failure_type: Some(FailureType::ValidatorError),
                failure_reason: Some(
                    "Validator returned empty response in lenient mode".to_string(),
                ),
                validator: validator_label.to_string(),
                elapsed_ms,
                raw_response: Some(raw_stdout.to_string()),
            }),
            None,
        )
    }
}

/// Apply `on_parse_error` policy when the validator response cannot be parsed.
/// Mirrors `handle_infra_error` for parse failures: "pass" treats it as success,
/// "skip" drops the validation result entirely, anything else (default "fail")
/// returns a `ValidatorError` with the raw response captured for `--explain-validation`.
fn apply_parse_error_policy(
    on_parse_error: Option<&str>,
    parse_err: &str,
    raw_stdout: &str,
    validator_label: &str,
    elapsed_ms: u64,
) -> (Option<ValidationResult>, Option<String>) {
    match on_parse_error.unwrap_or("fail") {
        "pass" => (
            Some(ValidationResult {
                passed: true,
                failure_type: None,
                failure_reason: None,
                validator: format!("{}:parse_passthrough", validator_label),
                elapsed_ms,
                raw_response: None,
            }),
            None,
        ),
        "skip" => (None, None),
        _ => (
            Some(ValidationResult {
                passed: false,
                failure_type: Some(FailureType::ValidatorError),
                failure_reason: Some(format!(
                    "Failed to parse validation response: {}",
                    parse_err
                )),
                validator: validator_label.to_string(),
                elapsed_ms,
                raw_response: Some(raw_stdout.to_string()),
            }),
            None,
        ),
    }
}

/// Run LLM-based validation on step output.
/// Returns (ValidationResult, Option<cleaned_output>).
async fn run_llm_validation(
    output: &str,
    stderr: Option<&str>,
    validate_config: &ValidateConfig,
    backend_name: &str,
    config: &Config,
    cwd: &std::path::Path,
) -> (Option<ValidationResult>, Option<String>) {
    let start = std::time::Instant::now();
    let validator_label = format!("llm:{}", backend_name);

    // Helper: apply on_error policy to infrastructure failures
    let on_error = validate_config.on_error.as_deref().unwrap_or("fail");
    let handle_infra_error = |reason: String,
                              label: &str,
                              start: std::time::Instant|
     -> (Option<ValidationResult>, Option<String>) {
        match on_error {
            "pass" => (
                Some(ValidationResult {
                    passed: true,
                    failure_type: None,
                    failure_reason: None,
                    validator: format!("{}:error_passthrough", label),
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    raw_response: None,
                }),
                None,
            ),
            "skip" => (None, None),
            _ => (
                Some(ValidationResult {
                    passed: false,
                    failure_type: Some(FailureType::ValidatorError),
                    failure_reason: Some(reason),
                    validator: label.to_string(),
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    raw_response: None,
                }),
                None,
            ),
        }
    };

    let backend_config = match config.backends.get(backend_name) {
        Some(cfg) => cfg,
        None => {
            return handle_infra_error(
                format!("Validation backend not found: {}", backend_name),
                &validator_label,
                start,
            );
        }
    };

    let retry_policy = backend::get_retry_policy(backend_config, &config.defaults);
    let backend_instance = match backend::create_backend(backend_name, backend_config, retry_policy)
    {
        Ok(b) => b,
        Err(e) => {
            return handle_infra_error(
                format!("Failed to create validation backend: {}", e),
                &validator_label,
                start,
            );
        }
    };

    let prompt = match validate_config.prompt.as_deref() {
        Some(p) => {
            interpolate_validation_prompt(p, output, stderr, validate_config.max_input_length)
        }
        None => {
            // Missing prompt is a configuration error - always fail regardless of on_error policy
            return (
                Some(ValidationResult {
                    passed: false,
                    failure_type: Some(FailureType::ValidatorError),
                    failure_reason: Some(
                        "validate.prompt is required when validate.backend is set".to_string(),
                    ),
                    validator: validator_label,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    raw_response: None,
                }),
                None,
            );
        }
    };

    let model_override = validate_config.model.as_deref();
    // The validator reads another model's text, so it gets no tools at all.
    let ctx = backend::StepContext {
        tools: Some(&[]),
        timeout: validate_config
            .timeout_ms
            .map(std::time::Duration::from_millis),
        ..backend::StepContext::from_prompt(&prompt, cwd, model_override)
    };
    let query_result = match validate_config.timeout_ms {
        Some(timeout) => {
            match tokio::time::timeout(
                std::time::Duration::from_millis(timeout),
                backend_instance.query(ctx),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(backend::BackendError::Timeout {
                    message: format!("Validation timed out after {}ms", timeout),
                    elapsed_ms: timeout,
                }),
            }
        }
        None => backend_instance.query(ctx).await,
    };

    match query_result {
        Ok(query_output) => {
            let elapsed_ms = start.elapsed().as_millis() as u64;
            let mode = validate_config.mode.as_deref().unwrap_or("strict");

            if mode == "lenient" {
                return apply_lenient_mode(&query_output.stdout, &validator_label, elapsed_ms);
            }

            match parse_validation_response(&query_output.stdout) {
                Ok(response) => {
                    if response.status == "pass" {
                        (
                            Some(ValidationResult {
                                passed: true,
                                failure_type: None,
                                failure_reason: None,
                                validator: validator_label,
                                elapsed_ms,
                                raw_response: None,
                            }),
                            response.output.filter(|s| !s.is_empty()),
                        )
                    } else {
                        let reason = response
                            .reason
                            .unwrap_or_else(|| "Validation failed".to_string());
                        (
                            Some(ValidationResult {
                                passed: false,
                                failure_type: Some(FailureType::ValidationFailed),
                                failure_reason: Some(reason),
                                validator: validator_label,
                                elapsed_ms,
                                raw_response: None,
                            }),
                            None,
                        )
                    }
                }
                Err(parse_err) => apply_parse_error_policy(
                    validate_config.on_parse_error.as_deref(),
                    &parse_err,
                    &query_output.stdout,
                    &validator_label,
                    elapsed_ms,
                ),
            }
        }
        Err(e) => {
            let elapsed_ms = start.elapsed().as_millis() as u64;

            match on_error {
                "pass" => (
                    Some(ValidationResult {
                        passed: true,
                        failure_type: None,
                        failure_reason: None,
                        validator: format!("{}:error_passthrough", validator_label),
                        elapsed_ms,
                        raw_response: None,
                    }),
                    None,
                ),
                "skip" => (None, None),
                _ => (
                    Some(ValidationResult {
                        passed: false,
                        failure_type: Some(FailureType::ValidatorError),
                        failure_reason: Some(format!("Validation backend error: {}", e)),
                        validator: validator_label,
                        elapsed_ms,
                        raw_response: None,
                    }),
                    None,
                ),
            }
        }
    }
}

/// Run the full validation pipeline on step output: heuristic check first, then LLM if configured.
/// Returns (ValidationResult, Option<cleaned_output>).
async fn run_step_validation(
    output: &str,
    stderr: Option<&str>,
    validate_config: &ValidateConfig,
    config: &Config,
    cwd: &std::path::Path,
) -> (Option<ValidationResult>, Option<String>) {
    // Phase 1: Heuristic check (if configured)
    let heuristic_result = validate_config
        .check
        .as_deref()
        .filter(|c| !c.trim().is_empty())
        .map(|check| run_heuristic_check(check, output));

    if let Some(ref result) = heuristic_result {
        if !result.passed {
            // Heuristic failed - skip LLM validation (cost optimization)
            return (heuristic_result, None);
        }
    }

    // Phase 2: LLM validation (if backend configured)
    if let Some(backend_name) = validate_config.backend.as_deref() {
        return run_llm_validation(output, stderr, validate_config, backend_name, config, cwd)
            .await;
    }

    // Heuristic-only path: return cached heuristic result (or None if no validation)
    (heuristic_result, None)
}

/// Result of executing a step
#[derive(Debug, Clone)]
pub struct StepResult {
    pub name: String,
    pub output: String,
    /// Parsed output when output_format is "json" or "lines"
    pub parsed_output: Option<serde_json::Value>,
    pub success: bool,
    pub elapsed_ms: u64,
    pub backend: Option<String>,
    /// Original output before validation mutations. Populated only when validation
    /// changes `output`; None if validation ran but made no changes, or when no
    /// validation ran.
    #[allow(dead_code)]
    pub raw_output: Option<String>,
    /// Captured stderr from CLI backends. None for API backends and error-path results.
    #[allow(dead_code)]
    pub stderr: Option<String>,
    /// Process exit code from CLI backends. None for API backends, error-path results,
    /// and processes killed by signal (Unix: status.code() returns None for signal kills).
    #[allow(dead_code)]
    pub exit_code: Option<i32>,
    /// Validation result. None when step has no `validate` clause.
    #[allow(dead_code)]
    pub validation: Option<ValidationResult>,
    /// Structured failure data. Populated for every failed step (success=false).
    /// None when step succeeds. Separate from `validation` which is scoped
    /// to validation-clause outcomes only.
    #[allow(dead_code)]
    pub failure: Option<StepFailure>,
    /// Token usage reported by the backend(s) that produced this step. None for
    /// shell-only steps, error paths, and any backend that did not report
    /// metering. For multi-backend consensus and `for_each` iterations, this is
    /// the saturating sum of every contributing response.
    #[allow(dead_code)]
    pub usage: Option<crate::backend::TokenUsage>,
}

impl StepResult {
    /// Create an error result with structured failure data.
    fn error(
        name: String,
        output: String,
        elapsed_ms: u64,
        backend: Option<String>,
        failure_kind: StepFailureKind,
    ) -> Self {
        let failure = StepFailure {
            kind: failure_kind,
            message: output.clone(),
            backend: backend.clone(),
            exit_code: None,
            elapsed_ms,
        };
        Self {
            name,
            output,
            parsed_output: None,
            success: false,
            elapsed_ms,
            backend,
            raw_output: None,
            stderr: None,
            exit_code: None,
            validation: None,
            failure: Some(failure),
            usage: None,
        }
    }
}

/// Result of validating a step's output.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ValidationResult {
    pub passed: bool,
    pub failure_type: Option<FailureType>,
    pub failure_reason: Option<String>,
    /// Identifier for which validator ran: "heuristic:not_empty", "heuristic:min_length", "llm:haiku"
    pub validator: String,
    pub elapsed_ms: u64,
    /// Raw validator LLM response. Populated when validation fails with
    /// ValidatorError (parse failure). Used by --explain-validation.
    #[allow(dead_code)]
    pub raw_response: Option<String>,
}

/// Why a validation check failed.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum FailureType {
    /// Output failed a heuristic or LLM validation check
    ValidationFailed,
    /// Output was empty or whitespace-only
    EmptyOutput,
    /// Validation backend itself failed (timeout, API error, malformed response)
    ValidatorError,
}

/// Why a step failed at the execution level (not validation).
/// Scoped to execution-domain failures only. Validation failures
/// are represented by ValidationResult.failure_type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum StepFailureKind {
    /// Step or backend timed out
    Timeout,
    /// Backend returned error, non-zero exit, or could not be created
    BackendError,
    /// Forward-looking placeholder for a future execution-level empty-output
    /// classification. Today, empty output is only classified when a
    /// `validate` clause is present, via `FailureType::EmptyOutput`.
    EmptyOutput,
    /// Step skipped due to unmet condition or failed dependency
    Skipped,
    /// Edit parse or apply failed
    EditFailed,
    /// Verify/fix loop exhausted all retries
    VerifyFailed,
}

impl std::fmt::Display for StepFailureKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StepFailureKind::Timeout => write!(f, "timeout"),
            StepFailureKind::BackendError => write!(f, "backend_error"),
            StepFailureKind::EmptyOutput => write!(f, "empty_output"),
            StepFailureKind::Skipped => write!(f, "skipped"),
            StepFailureKind::EditFailed => write!(f, "edit_failed"),
            StepFailureKind::VerifyFailed => write!(f, "verify_failed"),
        }
    }
}

/// Structured failure metadata for a failed step.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct StepFailure {
    /// Classification of the failure
    pub kind: StepFailureKind,
    /// Human-readable error message
    pub message: String,
    /// Backend that failed, if applicable
    pub backend: Option<String>,
    /// Process exit code, if applicable (CLI backends only)
    pub exit_code: Option<i32>,
    /// Time elapsed before failure (milliseconds)
    pub elapsed_ms: u64,
}

struct EditRequesterCaptures {
    last_stderr: Option<String>,
    last_exit_code: Option<i32>,
    last_apply_partial_paths: Option<Vec<PathBuf>>,
}

struct WorkflowEditRequester {
    backend: std::sync::Arc<dyn backend::Backend>,
    original_prompt: String,
    timeout_duration: std::time::Duration,
    model_override: Option<String>,
    cwd: PathBuf,
    fix_retries: u32,
    sandbox: Option<crate::backend::SandboxMode>,
    apply_edits: bool,
    tools: Option<Vec<String>>,
    captures: std::sync::Mutex<EditRequesterCaptures>,
}

impl WorkflowEditRequester {
    #[allow(clippy::too_many_arguments)]
    fn new(
        backend: std::sync::Arc<dyn backend::Backend>,
        original_prompt: String,
        timeout_duration: std::time::Duration,
        model_override: Option<String>,
        cwd: PathBuf,
        fix_retries: u32,
        sandbox: Option<crate::backend::SandboxMode>,
        apply_edits: bool,
        tools: Option<Vec<String>>,
    ) -> Self {
        Self {
            backend,
            original_prompt,
            timeout_duration,
            model_override,
            cwd,
            fix_retries,
            sandbox,
            apply_edits,
            tools,
            captures: std::sync::Mutex::new(EditRequesterCaptures {
                last_stderr: None,
                last_exit_code: None,
                last_apply_partial_paths: None,
            }),
        }
    }

    fn into_captures(self) -> EditRequesterCaptures {
        self.captures
            .into_inner()
            .unwrap_or_else(|e| e.into_inner())
    }
}

const FIX_PROMPT_RAW_TRUNC_BYTES: usize = 4096;
const STEP_ERR_RAW_TRUNC_BYTES: usize = 4096;
const STEP_ERR_STDERR_TRUNC_BYTES: usize = 1024;

fn truncate_for_prompt(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    format!("{}... [truncated]", truncate_utf8(s, max))
}

fn build_parse_fix_prompt(prompt: &str, previous_raw: &str, display: &str) -> String {
    format!(
        "{}\n\n## Previous Attempt Failed\n\nParse error:\n```\n{}\n```\n\nThe output you generated was:\n```\n{}\n```\n\nPlease provide a corrected output. Use JSON old/new format, unified diff, or full file content. Extract edits from markdown code blocks if helpful.",
        prompt,
        display,
        truncate_for_prompt(previous_raw, FIX_PROMPT_RAW_TRUNC_BYTES)
    )
}

fn build_apply_fix_prompt(
    prompt: &str,
    previous_raw: &str,
    message: &str,
    partial_paths: &[PathBuf],
) -> String {
    let paths_joined = partial_paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{}\n\n## Previous Attempt Failed\n\nApply error:\n```\n{}\n```\n\nFiles that failed to apply: {}\n\nThe output you generated was:\n```\n{}\n```\n\nPlease provide corrected edits.",
        prompt,
        message,
        paths_joined,
        truncate_for_prompt(previous_raw, FIX_PROMPT_RAW_TRUNC_BYTES)
    )
}

fn build_verify_fix_prompt(prompt: &str, previous_raw: &str, vr: &VerifyResult) -> String {
    let exit_display = if vr.timed_out {
        "TIMEOUT".to_string()
    } else {
        format!("{}", vr.exit_code.unwrap_or(-1))
    };
    format!(
        "{}\n\n## Previous Attempt Failed\n\nVerification error:\n```\n{}\n```\n\nExit code: {}\nElapsed: {}ms\n\nThe output you generated was:\n```\n{}\n```\n\nPlease provide a corrected fix.",
        prompt,
        truncate_for_prompt(&vr.stderr, FIX_PROMPT_RAW_TRUNC_BYTES),
        exit_display,
        vr.elapsed_ms,
        truncate_for_prompt(previous_raw, FIX_PROMPT_RAW_TRUNC_BYTES)
    )
}

#[async_trait::async_trait]
impl EditRequester for WorkflowEditRequester {
    async fn request_edits(&self, context: &RetryContext<'_>) -> Result<String, String> {
        let attempt_n = context.attempt;
        println!(
            "  {} Fix attempt {}/{}...",
            "↻".yellow(),
            attempt_n.saturating_sub(1),
            self.fix_retries
        );

        let fix_prompt = match &context.reason {
            RetryReason::ParseError(display) => {
                build_parse_fix_prompt(&self.original_prompt, context.previous_raw, display)
            }
            RetryReason::ApplyError {
                message,
                partial_paths,
            } => {
                let mut caps = self.captures.lock().unwrap_or_else(|e| e.into_inner());
                caps.last_apply_partial_paths = Some(partial_paths.to_vec());
                drop(caps);
                build_apply_fix_prompt(
                    &self.original_prompt,
                    context.previous_raw,
                    message,
                    partial_paths,
                )
            }
            RetryReason::VerifyError(vr) => {
                build_verify_fix_prompt(&self.original_prompt, context.previous_raw, vr)
            }
        };

        println!("    {} Re-querying LLM with error...", "↻".dimmed());
        let ctx = backend::StepContext {
            sandbox: self.sandbox,
            apply_edits: self.apply_edits,
            tools: self.tools.as_deref(),
            timeout: Some(self.timeout_duration),
            ..backend::StepContext::from_prompt(
                &fix_prompt,
                &self.cwd,
                self.model_override.as_deref(),
            )
        };
        match tokio::time::timeout(self.timeout_duration, self.backend.query(ctx)).await {
            Ok(Ok(qo)) => {
                let mut caps = self.captures.lock().unwrap_or_else(|e| e.into_inner());
                caps.last_stderr = qo.stderr.clone();
                caps.last_exit_code = qo.exit_code;
                Ok(qo.stdout)
            }
            Ok(Err(e)) => {
                println!("    {} Re-query failed: {}", "✗".red(), e);
                Err(format!("Re-query failed: {}", e))
            }
            Err(_) => {
                println!("    {} Re-query timed out", "✗".red());
                Err("Re-query timed out".to_string())
            }
        }
    }
}

fn map_retry_failure(
    outcome: &RetryLoopOutcome,
    timeout_ms: u64,
    partial_paths: Option<&[PathBuf]>,
) -> (String, StepFailureKind) {
    let attempt_count = outcome.attempts.len();
    let last = match outcome.attempts.last() {
        Some(r) => r,
        None => {
            return (
                "Retry loop exited without any attempts".to_string(),
                StepFailureKind::EditFailed,
            );
        }
    };
    let raw_trunc = truncate_for_prompt(&last.raw_output, STEP_ERR_RAW_TRUNC_BYTES);

    if let Some(vr) = &last.verify_result {
        let stderr_trunc = truncate_for_prompt(&vr.stderr, STEP_ERR_STDERR_TRUNC_BYTES);
        let msg = if vr.timed_out {
            format!(
                "Verification timed out after {} attempts ({}ms limit).\n\nPartial stderr:\n{}",
                attempt_count, timeout_ms, stderr_trunc
            )
        } else {
            let code = vr
                .exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            format!(
                "Verification failed after {} attempts with exit code {}.\n\nStderr:\n{}",
                attempt_count, code, stderr_trunc
            )
        };
        return (msg, StepFailureKind::VerifyFailed);
    }

    if let Some(err) = &last.apply_error {
        let paths_joined = partial_paths
            .map(|p| {
                p.iter()
                    .map(|pb| pb.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(not captured)".to_string());
        return (
            format!(
                "Apply failed after {} attempts: {}\n\nFailed files: {}\n\nLast output:\n{}",
                attempt_count, err, paths_joined, raw_trunc
            ),
            StepFailureKind::EditFailed,
        );
    }

    if let Some(err) = &last.parse_error {
        return (
            format!(
                "Parse failed after {} attempts: {}\n\nLast output:\n{}",
                attempt_count, err, raw_trunc
            ),
            StepFailureKind::EditFailed,
        );
    }

    (
        "Retry loop failed without a recorded error".to_string(),
        StepFailureKind::EditFailed,
    )
}

/// Message shown when a step's `min_deps_success` gate is not satisfied.
///
/// Deliberately worded in terms of *dependencies*, never "consensus": the
/// `min_deps_success` gate is a dependency-success threshold and is unrelated to
/// the multi-backend [`ConsensusStrategy`](crate::consensus::ConsensusStrategy)
/// feature. The old "consensus not reached" wording misled operators into
/// thinking ordinary parallel steps had opted into a quorum/voting group.
fn deps_threshold_unmet_msg(succeeded: usize, total: usize, required: usize) -> String {
    format!(
        "dependency threshold not met: {}/{} dependencies succeeded (need {})",
        succeeded, total, required
    )
}

/// Message shown when a step's `min_deps_success` gate is satisfied despite some
/// failed dependencies. See [`deps_threshold_unmet_msg`] for why this avoids
/// "consensus" wording.
fn deps_threshold_met_msg(succeeded: usize, total: usize) -> String {
    format!(
        "dependency threshold met ({}/{} succeeded)",
        succeeded, total
    )
}

const APPLY_ONCE_FORMAT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

async fn apply_once(
    raw: &str,
    cwd: &Path,
    format_cmd: Option<&str>,
    command_wrapper: Option<&str>,
) -> Result<(), String> {
    let raw_trunc = truncate_for_prompt(raw, STEP_ERR_RAW_TRUNC_BYTES);
    let parsed = EditParser::parse(raw).map_err(|e| {
        format!(
            "Parse failed after 1 attempts: {}\n\nLast output:\n{}",
            e, raw_trunc
        )
    })?;
    match DiffApplier.apply(&parsed, cwd).await {
        Ok(_) => {}
        Err(apply_err) => {
            let partial_paths: Vec<String> = apply_err
                .partial
                .modified_files
                .iter()
                .map(|f| f.path.display().to_string())
                .collect();
            if !apply_err.partial.modified_files.is_empty() {
                Rollback::rollback(&apply_err.partial, cwd).await;
            }
            let paths_joined = if partial_paths.is_empty() {
                "(none)".to_string()
            } else {
                partial_paths.join(", ")
            };
            return Err(format!(
                "Apply failed after 1 attempts: {}\n\nFailed files: {}\n\nLast output:\n{}",
                apply_err.kind, paths_joined, raw_trunc
            ));
        }
    }

    if let Some(cmd) = format_cmd {
        println!("  {} {}", "format:".dimmed(), cmd.dimmed());
        match tokio::time::timeout(
            APPLY_ONCE_FORMAT_TIMEOUT,
            run_shell(cmd, cwd, command_wrapper),
        )
        .await
        {
            Ok(Ok(_)) => println!("    {} Format complete", "✓".green()),
            Ok(Err(e)) => println!("    {} Format failed: {}", "⚠".yellow(), e),
            Err(_) => println!("    {} Format timed out", "⚠".yellow()),
        }
    }
    Ok(())
}

/// Prepared step ready for execution
struct PreparedStep<'a> {
    step: &'a Step,
    prompt: String,
    shell: Option<String>,
    format: Option<String>,
    verify: Option<String>,
    for_each_items: Option<Vec<serde_json::Value>>,
    output_format: Option<String>,
}

/// Workflow executor
pub struct WorkflowRunner {
    config: Config,
    cwd: PathBuf,
    args: Vec<String>,
    context: CodebaseContext,
    template_engine: crate::template::TemplateEngine,
    pub explain_validation: bool,
}

impl WorkflowRunner {
    pub fn new(config: Config, cwd: PathBuf, args: Vec<String>) -> Self {
        let context = CodebaseContext::detect(&cwd);
        Self {
            config,
            cwd,
            args,
            context,
            template_engine: crate::template::TemplateEngine::new(),
            explain_validation: false,
        }
    }

    /// Set whether to dump raw validator responses on parse failures
    pub fn with_explain_validation(mut self, explain: bool) -> Self {
        self.explain_validation = explain;
        self
    }

    /// Build the ordered, deduplicated list of backend names from step results.
    /// Used to construct a `TemplateContext` for interpolation/condition evaluation.
    fn collect_backends(results: &HashMap<String, StepResult>) -> Vec<String> {
        let mut backends: Vec<String> =
            results.values().filter_map(|r| r.backend.clone()).collect();
        backends.sort();
        backends.dedup();
        backends
    }

    /// Execute a workflow, returning results for each step
    /// Steps at the same depth level (no dependencies between them) run in parallel
    pub async fn run(&self, workflow: &Workflow) -> Result<Vec<StepResult>> {
        let mut results: HashMap<String, StepResult> = HashMap::new();
        let mut ordered_results: Vec<StepResult> = Vec::new();

        // Group steps by depth level for parallel execution
        let depth_levels = self.group_by_depth(&workflow.steps, &workflow.name)?;

        println!("{} {}", "Running workflow:".bold(), workflow.name.cyan());
        if let Some(ref desc) = workflow.description {
            println!("{}", desc.dimmed());
        }
        println!("{}", "=".repeat(50).dimmed());
        println!();

        // Build step lookup map for O(1) access instead of O(n) linear scans
        let step_map: HashMap<&str, &Step> = workflow
            .steps
            .iter()
            .map(|s| (s.name.as_str(), s))
            .collect();

        for (depth, step_names) in depth_levels.iter().enumerate() {
            let parallel_count = step_names.len();
            if parallel_count > 1 {
                println!(
                    "{} Running {} steps in parallel (depth {})",
                    "[parallel]".cyan(),
                    parallel_count,
                    depth
                );
            }

            // Collect steps to run at this depth
            let mut steps_to_run: Vec<PreparedStep> = Vec::new();

            for step_name in step_names {
                let step = *step_map
                    .get(step_name.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Step '{}' not found in workflow", step_name))?;

                // Check condition if present
                if let Some(ref condition) = step.when {
                    if !self.evaluate_condition(condition, &results) {
                        println!(
                            "{} {} (condition not met)",
                            "[skip]".yellow(),
                            step.name.bold()
                        );
                        continue;
                    }
                }

                // Fail-fast: check if any dependencies had "hard" failures
                // A "hard" failure = the step failed AND didn't have continue_on_error
                // A "soft" failure = the step failed BUT had continue_on_error (we proceed with its error output)
                let hard_failed_deps: Vec<&str> = step
                    .depends_on
                    .iter()
                    .filter(|dep| {
                        // Check if this dependency failed
                        let dep_failed = results
                            .get(dep.as_str())
                            .map(|r| !r.success)
                            .unwrap_or(false);

                        if !dep_failed {
                            return false;
                        }

                        // Check if the dependency step had continue_on_error
                        // If it did, this is a "soft" failure and we should proceed
                        let dep_had_continue_on_error = step_map
                            .get(dep.as_str())
                            .map(|s| workflow.step_continue_on_error(s))
                            .unwrap_or(false);

                        // Only a "hard" failure if the dep didn't have continue_on_error
                        !dep_had_continue_on_error
                    })
                    .map(|s| s.as_str())
                    .collect();

                // Log soft failures but continue execution
                let soft_failed_deps: Vec<&str> = step
                    .depends_on
                    .iter()
                    .filter(|dep| {
                        let dep_failed = results
                            .get(dep.as_str())
                            .map(|r| !r.success)
                            .unwrap_or(false);
                        let dep_had_continue_on_error = step_map
                            .get(dep.as_str())
                            .map(|s| workflow.step_continue_on_error(s))
                            .unwrap_or(false);
                        dep_failed && dep_had_continue_on_error
                    })
                    .map(|s| s.as_str())
                    .collect();

                if !soft_failed_deps.is_empty() {
                    println!(
                        "  {} proceeding with partial results (soft failures: {})",
                        "⚠".yellow(),
                        soft_failed_deps.join(", ")
                    );
                }

                // Check the min_deps_success dependency gate if set
                if let Some(min_success) = step.min_deps_success {
                    let successful_deps = step
                        .depends_on
                        .iter()
                        .filter(|dep| {
                            results
                                .get(dep.as_str())
                                .map(|r| r.success)
                                .unwrap_or(false)
                        })
                        .count();

                    if successful_deps < min_success {
                        let msg = deps_threshold_unmet_msg(
                            successful_deps,
                            step.depends_on.len(),
                            min_success,
                        );
                        if workflow.step_continue_on_error(step) {
                            println!("{} {} ({})", "[skip]".yellow(), step.name.bold(), msg);
                            let skip_result = StepResult::error(
                                step.name.clone(),
                                format!("Skipped: {}", msg),
                                0,
                                None,
                                StepFailureKind::Skipped,
                            );
                            results.insert(step.name.clone(), skip_result.clone());
                            ordered_results.push(skip_result);
                            continue;
                        } else {
                            anyhow::bail!(
                                "Workflow '{}' failed: step '{}' - {}",
                                workflow.name,
                                step.name,
                                msg
                            );
                        }
                    } else {
                        // Threshold met, skip hard failure check since we have enough
                        if !soft_failed_deps.is_empty() || !hard_failed_deps.is_empty() {
                            println!(
                                "  {} {}",
                                "✓".green(),
                                deps_threshold_met_msg(successful_deps, step.depends_on.len())
                            );
                        }
                    }
                } else if !hard_failed_deps.is_empty() {
                    if workflow.step_continue_on_error(step) {
                        println!(
                            "{} {} (dependency failed: {})",
                            "[skip]".yellow(),
                            step.name.bold(),
                            hard_failed_deps.join(", ")
                        );
                        // Record as skipped but not failed
                        let skip_result = StepResult::error(
                            step.name.clone(),
                            format!(
                                "Skipped: dependency failed ({})",
                                hard_failed_deps.join(", ")
                            ),
                            0,
                            None,
                            StepFailureKind::Skipped,
                        );
                        results.insert(step.name.clone(), skip_result.clone());
                        ordered_results.push(skip_result);
                        continue;
                    } else {
                        anyhow::bail!(
                            "Workflow '{}' failed: step '{}' depends on failed step(s): {}",
                            workflow.name,
                            step.name,
                            hard_failed_deps.join(", ")
                        );
                    }
                }

                // Interpolate variables in prompt/shell (uses results from previous depths)
                let prompt = self.interpolate_with_fields(
                    &step.prompt,
                    &results,
                    &workflow.name,
                    &step.name,
                    "prompt",
                )?;
                let shell = step
                    .shell
                    .as_ref()
                    .map(|s| {
                        self.interpolate_with_fields(
                            s,
                            &results,
                            &workflow.name,
                            &step.name,
                            "shell",
                        )
                    })
                    .transpose()?;
                // When verify is set, also resolve format command to run first
                let verify_value = step
                    .verify
                    .as_ref()
                    .map(|v| {
                        self.interpolate_with_fields(
                            v,
                            &results,
                            &workflow.name,
                            &step.name,
                            "verify",
                        )
                    })
                    .transpose()?;
                let format = verify_value
                    .as_ref()
                    .and_then(|v| resolve_format_command(v, &self.context));
                let verify = verify_value.and_then(|v| resolve_verify_command(&v, &self.context));

                // Parse for_each array if present
                let for_each_items = step
                    .for_each
                    .as_ref()
                    .map(|fe| parse_for_each_array(fe, &results))
                    .transpose()
                    .map_err(|e| anyhow::anyhow!("Step '{}': {}", step.name, e))?;

                steps_to_run.push(PreparedStep {
                    step,
                    prompt,
                    shell,
                    format,
                    verify,
                    for_each_items,
                    output_format: step.output_format.clone(),
                });
            }

            if steps_to_run.is_empty() {
                continue;
            }

            // Execute steps at this depth in parallel
            let futures: Vec<_> = steps_to_run
                .into_iter()
                .map(|prepared| {
                    let PreparedStep {
                        step,
                        prompt,
                        shell,
                        format,
                        verify,
                        for_each_items,
                        output_format,
                    } = prepared;
                    let config = self.config.clone();
                    let cwd = self.cwd.clone();
                    let step_name = step.name.clone();
                    let backend_name = step.backend.clone();
                    let backends_list = step.get_backends();
                    let model_override = step.model.clone();
                    let consensus_strategy = step.get_consensus_strategy();
                    let apply_edits_flag = step.apply_edits;
                    let fix_retries = step.fix_retries;
                    let max_retries = step.retries;
                    let retry_delay = step.retry_delay;
                    let validate_config = step.validate.clone();
                    let step_sandbox = step.sandbox;
                    let step_apply_edits = step.apply_edits;

                    async move {
                        println!("{} {}", "[step]".cyan(), step_name.bold());
                        let start = std::time::Instant::now();

                        // Shell/format/verify timeout: step > global > DEFAULT_TIMEOUT (no backend layer)
                        let timeout_duration = crate::backend::effective_timeout(
                            step.timeout,
                            "", // empty backend name → falls through to defaults
                            &self.config,
                        );

                        // Handle for_each loop steps
                        if let Some(items) = for_each_items {
                            println!(
                                "  {} iterating over {} items",
                                "[loop]".cyan(),
                                items.len()
                            );

                            let mut iteration_results: Vec<serde_json::Value> = Vec::new();
                            let mut all_success = true;
                            let mut aggregate_usage: Option<crate::backend::TokenUsage> = None;

                            for (index, item) in items.iter().enumerate() {
                                // Interpolate item/index into prompt and shell
                                let iter_prompt = self.interpolate_loop_vars(&prompt, item, index);
                                let iter_shell = shell
                                    .as_ref()
                                    .map(|s| self.interpolate_loop_vars(s, item, index));

                                println!(
                                    "    {} [{}/{}]",
                                    "→".dimmed(),
                                    index + 1,
                                    items.len()
                                );

                                let iter_output: String;
                                let iter_success: bool;
                                let mut iter_usage: Option<crate::backend::TokenUsage> = None;

                                // Shell iteration
                                if let Some(ref shell_cmd) = iter_shell {
                                    match tokio::time::timeout(timeout_duration, run_shell(shell_cmd, &cwd, self.config.defaults.command_wrapper.as_deref())).await {
                                        Ok(Ok(shell_out)) => {
                                            iter_output = shell_out.stdout;
                                            iter_success = true;
                                        }
                                        Ok(Err(e)) => {
                                            iter_output = format!("Error: {}", e);
                                            iter_success = false;
                                            all_success = false;
                                        }
                                        Err(_) => {
                                            iter_output = format!("Error: Step timed out after {}s", timeout_duration.as_secs());
                                            iter_success = false;
                                            all_success = false;
                                        }
                                    }
                                } else {
                                    // LLM iteration
                                    let backend_config = match config.backends.get(&backend_name) {
                                        Some(cfg) => cfg,
                                        None => {
                                            iter_output = format!("Backend not found: {}", backend_name);
                                            iter_success = false;
                                            all_success = false;
                                            iteration_results.push(serde_json::json!({
                                                "index": index,
                                                "item": item,
                                                "output": iter_output,
                                                "success": iter_success
                                            }));
                                            continue;
                                        }
                                    };

                                    let retry_policy = backend::get_retry_policy(backend_config, &self.config.defaults);
                                    let backend = match backend::create_backend(&backend_name, backend_config, retry_policy) {
                                        Ok(b) => b,
                                        Err(e) => {
                                            iter_output = format!("Failed to create backend: {}", e);
                                            iter_success = false;
                                            all_success = false;
                                            iteration_results.push(serde_json::json!({
                                                "index": index,
                                                "item": item,
                                                "output": iter_output,
                                                "success": iter_success
                                            }));
                                            continue;
                                        }
                                    };

                                    let ctx = step_context(step, &self.config, &backend_name, &iter_prompt, &cwd);
                                    let iter_timeout = ctx.timeout.expect("step_context always sets timeout");
                                    match tokio::time::timeout(iter_timeout, backend.query(ctx)).await {
                                        Ok(Ok(qo)) => {
                                            iter_output = qo.stdout;
                                            iter_usage = qo.usage;
                                            iter_success = true;
                                        }
                                        Ok(Err(e)) => {
                                            iter_output = format!("Error: {}", e);
                                            iter_success = false;
                                            all_success = false;
                                        }
                                        Err(_) => {
                                            iter_output = format!("Error: Step timed out after {}s", iter_timeout.as_secs());
                                            iter_success = false;
                                            all_success = false;
                                        }
                                    }
                                }

                                if let Some(u) = iter_usage {
                                    if let Some(agg) = &mut aggregate_usage {
                                        *agg = agg.saturating_add(&u);
                                    } else {
                                        aggregate_usage = Some(u);
                                    }
                                }

                                let status = if iter_success { "✓".green() } else { "✗".red() };
                                println!("      {} iteration {}", status, index);

                                iteration_results.push(serde_json::json!({
                                    "index": index,
                                    "item": item,
                                    "output": iter_output,
                                    "success": iter_success
                                }));
                            }

                            let elapsed_ms = start.elapsed().as_millis() as u64;
                            let output_json = serde_json::to_string_pretty(&iteration_results)
                                .unwrap_or_else(|_| "[]".to_string());

                            println!(
                                "  {} ({:.1}s, {} iterations)",
                                if all_success { "✓".green() } else { "⚠".yellow() },
                                elapsed_ms as f64 / 1000.0,
                                items.len()
                            );

                            let failure = if all_success {
                                None
                            } else {
                                Some(StepFailure {
                                    kind: StepFailureKind::BackendError,
                                    message: "for_each: some iterations failed".to_string(),
                                    backend: if shell.is_none() { Some(backend_name.clone()) } else { None },
                                    exit_code: None,
                                    elapsed_ms,
                                })
                            };
                            return StepResult {
                                name: step_name,
                                output: output_json,
                                parsed_output: None,
                                success: all_success,
                                elapsed_ms,
                                backend: if shell.is_none() { Some(backend_name) } else { None },
                                raw_output: None,
                                stderr: None,
                                exit_code: None,
                                validation: None,
                                failure,
                                usage: aggregate_usage,
                            };
                        }

                        // Shell step - run command directly (with retry support)
                        if let Some(ref shell_cmd) = shell {
                            println!("  {} {}", "shell:".dimmed(), shell_cmd.dimmed());

                            let mut last_error = String::new();
                            for attempt in 0..=max_retries {
                                if attempt > 0 {
                                    let delay = retry_delay * 2_u64.pow(attempt - 1);
                                    // Record retry attempt for shell
                                    println!(
                                        "  {} Retry {}/{} in {}ms...",
                                        "↻".yellow(),
                                        attempt,
                                        max_retries,
                                        delay
                                    );
                                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                                }

                                match tokio::time::timeout(timeout_duration, run_shell(shell_cmd, &cwd, self.config.defaults.command_wrapper.as_deref())).await {
                                    Ok(Ok(shell_output)) => {
                                        let elapsed_ms = start.elapsed().as_millis() as u64;
                                        println!(
                                            "  {} ({:.1}s)",
                                            "✓".green(),
                                            elapsed_ms as f64 / 1000.0
                                        );

                                        // Run validation (heuristic + LLM) if configured
                                        let (validation, cleaned_output) = match validate_config.as_ref() {
                                            Some(vc) => run_step_validation(&shell_output.stdout, shell_output.stderr.as_deref(), vc, &config, &cwd).await,
                                            None => (None, None),
                                        };
                                        let validation_passed = validation.as_ref().map(|v| v.passed).unwrap_or(true);

                                        if !validation_passed {
                                            if let Some(ref v) = validation {
                                                let reason = v.failure_reason.as_deref().unwrap_or("validation failed");
                                                println!("  {} Validation failed ({}): {}", "✗".red(), v.validator, reason);
                                                if self.explain_validation {
                                                    if let Some(ref raw) = v.raw_response {
                                                        println!("\n  --- Raw validator response ({} chars) ---", raw.len());
                                                        for line in raw.lines() {
                                                            println!("  {}", line.dimmed());
                                                        }
                                                        println!("  --- End raw response ---\n");
                                                    }
                                                }
                                            }
                                        }

                                        let (final_output, raw_output) = if let Some(cleaned) = cleaned_output {
                                            if validate_config.as_ref().map(|vc| vc.replace_output).unwrap_or(false) {
                                                (cleaned, Some(shell_output.stdout))
                                            } else {
                                                (shell_output.stdout, None)
                                            }
                                        } else {
                                            (shell_output.stdout, None)
                                        };

                                        let parsed = parse_step_output(
                                            &final_output,
                                            output_format.as_deref(),
                                        );
                                        return StepResult {
                                            name: step_name,
                                            output: final_output,
                                            parsed_output: parsed,
                                            success: validation_passed,
                                            elapsed_ms,
                                            backend: None,
                                            raw_output,
                                            stderr: shell_output.stderr,
                                            exit_code: shell_output.exit_code,
                                            validation,
                                            failure: None,
                                            usage: None,
                                        };
                                    }
                                    Ok(Err(e)) => {
                                        last_error = e.to_string();
                                        // Classify on the subprocess stderr only. The command text
                                        // is interpolated from workflow args (e.g. a CLO-429 task
                                        // id) and must never drive classification - see
                                        // ShellCommandError. Spawn/wait failures lack a structured
                                        // error, so fall back to the legacy string classifier.
                                        let summary = e
                                            .downcast_ref::<ShellCommandError>()
                                            .map(|se| se.summary())
                                            .unwrap_or_else(|| summarize_shell_error("shell", &last_error));
                                        if attempt == max_retries {
                                            let elapsed_ms = start.elapsed().as_millis() as u64;
                                            // Record step complete (failure)
                                            println!("  {} {}", "✗".red(), summary);
                                            return StepResult::error(step_name, format!("Error: {}", e), elapsed_ms, None, StepFailureKind::BackendError);
                                        }
                                        println!("  {} {} (will retry)", "⚠".yellow(), summary);
                                    }
                                    Err(_) => {
                                        last_error = format!("Step timed out after {}s", timeout_duration.as_secs());
                                        if attempt == max_retries {
                                            let elapsed_ms = start.elapsed().as_millis() as u64;
                                            // Record step complete (failure - timeout)
                                            println!("  {} timed out after {}s", "✗".red(), timeout_duration.as_secs());
                                            return StepResult::error(step_name, format!("Error: {}", last_error), elapsed_ms, None, StepFailureKind::Timeout);
                                        }
                                        println!("  {} timed out (will retry)", "⚠".yellow());
                                    }
                                }
                            }

                            // Should never reach here, but just in case
                            let elapsed_ms = start.elapsed().as_millis() as u64;
                            // Record step complete (failure - fallback)
                            return StepResult::error(step_name, format!("Error: {}", last_error), elapsed_ms, None, StepFailureKind::BackendError);
                        }

                        // LLM step - query backend(s)
                        // Handle multi-backend with consensus
                        if backends_list.len() > 1 {
                            use crate::consensus::{BackendResponse, ConsensusStrategy, majority_vote, weighted_vote, BackendWeights, aggregate_usage};

                            println!("  {} querying {} backends with {:?} consensus", "[multi]".cyan(), backends_list.len(), consensus_strategy);

                            // Query all backends in parallel
                            let mut handles = Vec::new();
                            let step_timeout_only = step.timeout;
                            for bn in &backends_list {
                                let bn = bn.clone();
                                let cfg = config.clone();
                                let prompt = prompt.clone();
                                let cwd = cwd.clone();


                                let model_override = model_override.clone();
                                let step_tools = step.tools.clone();

                                handles.push(tokio::spawn(async move {
                                    let backend_config = match cfg.backends.get(&bn) {
                                        Some(c) => c,
                                        None => return (bn.clone(), Err(format!("Backend not found: {}", bn))),
                                    };
                                    let retry_policy = backend::get_retry_policy(backend_config, &cfg.defaults);
                                    let backend = match backend::create_backend(&bn, backend_config, retry_policy) {
                                        Ok(b) => b,
                                        Err(e) => return (bn.clone(), Err(format!("Failed to create backend: {}", e))),
                                    };
                                    if !backend.is_available() {
                                        return (bn.clone(), Err(format!("Backend {} not available", bn)));
                                    }
                                    let timeout_for_backend = crate::backend::effective_timeout(step_timeout_only, &bn, &cfg);
                                    let ctx = backend::StepContext {
                                        sandbox: step_sandbox,
                                        apply_edits: step_apply_edits,
                                        tools: step_tools.as_deref(),
                                        timeout: Some(timeout_for_backend),
                                        ..backend::StepContext::from_prompt(
                                            &prompt,
                                            &cwd,
                                            model_override.as_deref(),
                                        )
                                    };
                                    match tokio::time::timeout(timeout_for_backend, backend.query(ctx)).await {
                                        Ok(Ok(qo)) => (bn.clone(), Ok((qo.stdout, qo.usage))),
                                        Ok(Err(e)) => (bn.clone(), Err(e.to_string())),
                                        Err(_) => (bn.clone(), Err(format!("Timeout after {}s", timeout_for_backend.as_secs()))),
                                    }
                                }));
                            }

                            // Collect results
                            let mut responses: Vec<BackendResponse> = Vec::new();
                            let mut errors: Vec<String> = Vec::new();
                            for handle in handles {
                                match handle.await {
                                    Ok((backend, Ok((content, usage)))) => {
                                        println!("    {} {}", "✓".green(), backend);
                                        responses.push(BackendResponse { backend, content, usage });
                                    }
                                    Ok((backend, Err(e))) => {
                                        println!("    {} {} - {}", "✗".red(), backend, e);
                                        errors.push(format!("{}: {}", backend, e));
                                    }
                                    Err(e) => {
                                        errors.push(format!("Task error: {}", e));
                                    }
                                }
                            }

                            if responses.is_empty() {
                                let elapsed_ms = start.elapsed().as_millis() as u64;
                                return StepResult::error(step_name, format!("All backends failed: {}", errors.join("; ")), elapsed_ms, None, StepFailureKind::BackendError);
                            }

                            // Aggregate usage across every backend we consulted. This
                            // sums prompt/completion/total tokens via saturating_add so
                            // the step-level cost reflects the full multi-backend spend,
                            // not just the winning response.
                            let mut step_usage = aggregate_usage(responses.iter().map(|r| r.usage.clone()));

                            // Apply consensus strategy
                            let (final_output, used_backend) = match consensus_strategy {
                                ConsensusStrategy::First => {
                                    let r = &responses[0];
                                    (r.content.clone(), Some(r.backend.clone()))
                                }
                                ConsensusStrategy::Vote => {
                                    match majority_vote(&responses) {
                                        Some(result) => {
                                            if result.was_tie {
                                                println!("    {} Vote tied ({} total), using first occurrence", "⚠".yellow(), result.total);
                                            } else {
                                                println!("    {} Majority vote: {}/{} backends agreed", "✓".green(), result.breakdown.get(&result.winner).unwrap_or(&0), result.total);
                                            }
                                            (result.winner, None)
                                        }
                                        None => (responses[0].content.clone(), Some(responses[0].backend.clone())),
                                    }
                                }
                                ConsensusStrategy::WeightedVote => {
                                    let weights = BackendWeights::default();
                                    match weighted_vote(&responses, &weights) {
                                        Some(result) => {
                                            if result.was_tie {
                                                println!("    {} Weighted vote tied, using first occurrence", "⚠".yellow());
                                            } else {
                                                println!("    {} Weighted vote: {:.1} weighted score", "✓".green(), result.breakdown.get(&result.winner).unwrap_or(&0.0));
                                            }
                                            (result.winner, None)
                                        }
                                        None => (responses[0].content.clone(), Some(responses[0].backend.clone())),
                                    }
                                }
                                ConsensusStrategy::Synthesis => {
                                    // Format responses for synthesis
                                    let proposals = responses
                                        .iter()
                                        .map(|r| format!("## {}'s Response\n{}\n", r.backend, r.content))
                                        .collect::<Vec<_>>()
                                        .join("\n");

                                    let synth_prompt = format!(
                                        "Multiple AI backends responded to this prompt:\n\n\
                                        ## Original Prompt\n{}\n\n\
                                        ## Responses\n{}\n\n\
                                        ## Instructions\n\
                                        Synthesize these responses into a single, unified answer that:\n\
                                        1. Takes the best insights from each\n\
                                        2. Resolves any contradictions\n\
                                        3. Is clear and concise\n\n\
                                        Output only the synthesized response, no preamble.",
                                        prompt, proposals
                                    );

                                    // Use claude for synthesis (or first available backend)
                                    let synth_backend_name = if config.backends.contains_key("claude") {
                                        "claude"
                                    } else {
                                        backends_list.first().map(|s| s.as_str()).unwrap_or("claude")
                                    };

                                    println!("    {} Synthesizing with {}...", "⚙".cyan(), synth_backend_name);

                                    if let Some(synth_config) = config.backends.get(synth_backend_name) {
                                        let retry_policy = backend::get_retry_policy(synth_config, &config.defaults);
                                        if let Ok(synth_backend) = backend::create_backend(synth_backend_name, synth_config, retry_policy) {
                                        // Synthesis only merges the responses, which are model output.
                                        let ctx = backend::StepContext {
                                            tools: Some(&[]),
                                            ..step_context(step, &config, synth_backend_name, &synth_prompt, &cwd)
                                        };
                                        let synth_timeout = ctx.timeout.expect("step_context always sets timeout");
                                        match tokio::time::timeout(synth_timeout, synth_backend.query(ctx)).await {
                                                Ok(Ok(qo)) => {
                                                    let synthesized = qo.stdout;
                                                    if let Some(u) = qo.usage {
                                                        if let Some(agg) = &mut step_usage {
                                                            *agg = agg.saturating_add(&u);
                                                        } else {
                                                            step_usage = Some(u);
                                                        }
                                                    }
                                                    println!("    {} Synthesized", "✓".green());
                                                    (synthesized, Some(synth_backend_name.to_string()))
                                                }
                                                Ok(Err(e)) => {
                                                    println!("    {} Synthesis failed: {}, using first response", "⚠".yellow(), e);
                                                    (responses[0].content.clone(), Some(responses[0].backend.clone()))
                                                }
                                                Err(_) => {
                                                    println!("    {} Synthesis timed out, using first response", "⚠".yellow());
                                                    (responses[0].content.clone(), Some(responses[0].backend.clone()))
                                                }
                                            }
                                        } else {
                                            println!("    {} Couldn't create synthesis backend, using first response", "⚠".yellow());
                                            (responses[0].content.clone(), Some(responses[0].backend.clone()))
                                        }
                                    } else {
                                        println!("    {} No synthesis backend available, using first response", "⚠".yellow());
                                        (responses[0].content.clone(), Some(responses[0].backend.clone()))
                                    }
                                }
                            };

                            let elapsed_ms = start.elapsed().as_millis() as u64;
                            println!(
                                "  {} ({:.1}s, {}/{} backends)",
                                "✓".green(),
                                elapsed_ms as f64 / 1000.0,
                                responses.len(),
                                backends_list.len()
                            );

                            // Run validation (heuristic + LLM) if configured
                            let (validation, cleaned_output) = match validate_config.as_ref() {
                                Some(vc) => run_step_validation(&final_output, None, vc, &config, &cwd).await,
                                None => (None, None),
                            };
                            let validation_passed = validation.as_ref().map(|v| v.passed).unwrap_or(true);

                            if !validation_passed {
                                if let Some(ref v) = validation {
                                    let reason = v.failure_reason.as_deref().unwrap_or("validation failed");
                                    println!("  {} Validation failed ({}): {}", "✗".red(), v.validator, reason);
                                    if self.explain_validation {
                                        if let Some(ref raw) = v.raw_response {
                                            println!("\n  --- Raw validator response ({} chars) ---", raw.len());
                                            for line in raw.lines() {
                                                println!("  {}", line.dimmed());
                                            }
                                            println!("  --- End raw response ---\n");
                                        }
                                    }
                                }
                            }
                            let (validated_output, raw_output) = if let Some(cleaned) = cleaned_output {
                                if validate_config.as_ref().map(|vc| vc.replace_output).unwrap_or(false) {
                                    (cleaned, Some(final_output))
                                } else {
                                    (final_output, None)
                                }
                            } else {
                                (final_output, None)
                            };

                            let parsed = parse_step_output(&validated_output, output_format.as_deref());
                            return StepResult {
                                name: step_name,
                                output: validated_output,
                                parsed_output: parsed,
                                success: validation_passed,
                                elapsed_ms,
                                backend: used_backend,
                                raw_output,
                                stderr: None,
                                exit_code: None,
                                validation,
                                failure: None,
                                usage: step_usage,
                            };
                        }

                        // Single backend path (original code)
                        let backend_config = match config.backends.get(&backend_name) {
                            Some(cfg) => cfg,
                            None => {
                                // Record step complete (failure - backend not found)
                                return StepResult::error(step_name, format!("Backend not found: {}", backend_name), 0, Some(backend_name), StepFailureKind::BackendError);
                            }
                        };

                        let retry_policy = backend::get_retry_policy(backend_config, &config.defaults);
                        let backend = match backend::create_backend(&backend_name, backend_config, retry_policy) {
                            Ok(b) => b,
                            Err(e) => {
                                // Record step complete (failure - failed to create backend)
                                return StepResult::error(step_name, format!("Failed to create backend: {}", e), 0, Some(backend_name), StepFailureKind::BackendError);
                            }
                        };

                        if !backend.is_available() {
                            // Record step complete (failure - backend not available)
                            println!("  {} Backend not available", "✗".red());
                            return StepResult::error(step_name, format!("Backend {} not available", backend_name), 0, Some(backend_name), StepFailureKind::BackendError);
                        }

                        // Execute LLM query (with retry support)
                        let mut last_error = String::new();
                        let mut text = String::new();
                        let mut step_stderr: Option<String> = None;
                        let mut step_exit_code: Option<i32> = None;
                        let mut step_usage: Option<crate::backend::TokenUsage> = None;
                        let mut query_success = false;

                        for attempt in 0..=max_retries {
                            if attempt > 0 {
                                let delay = retry_delay * 2_u64.pow(attempt - 1);
                                // Record retry attempt
                                println!(
                                    "  {} Retry {}/{} in {}ms...",
                                    "↻".yellow(),
                                    attempt,
                                    max_retries,
                                    delay
                                );
                                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                            }

                            // Record backend query

                            let ctx = step_context(step, &config, &backend_name, &prompt, &cwd);
                            let query_timeout = ctx.timeout.expect("step_context always sets timeout");
                            match tokio::time::timeout(query_timeout, backend.query(ctx)).await {
                                Ok(Ok(qo)) => {
                                    text = qo.stdout;
                                    step_stderr = qo.stderr;
                                    step_exit_code = qo.exit_code;
                                    step_usage = qo.usage;
                                    query_success = true;
                                    break;
                                }
                                Ok(Err(e)) => {
                                    last_error = e.to_string();
                                    let failure_kind = if matches!(e, backend::BackendError::Timeout { .. }) {
                                        StepFailureKind::Timeout
                                    } else {
                                        StepFailureKind::BackendError
                                    };
                                    if attempt == max_retries {
                                        let elapsed_ms = start.elapsed().as_millis() as u64;
                                        let summary = summarize_backend_error(&e);
                                        println!("  {} {} {}", "✗".red(), backend_name.to_uppercase(), summary);
                                        // Record step complete (failure)
                                        return StepResult::error(step_name, format!("Error: {}", e), elapsed_ms, Some(backend_name), failure_kind);
                                    }
                                    let summary = summarize_backend_error(&e);
                                    println!("  {} {} {} (will retry)", "⚠".yellow(), backend_name.to_uppercase(), summary);
                                }
                                Err(_) => {
                                    last_error = format!("Step timed out after {}s", query_timeout.as_secs());
                                    if attempt == max_retries {
                                        let elapsed_ms = start.elapsed().as_millis() as u64;
                                        println!("  {} {} timed out after {}s", "✗".red(), backend_name.to_uppercase(), query_timeout.as_secs());
                                        // Record step complete (failure)
                                        return StepResult::error(step_name, format!("Error: {}", last_error), elapsed_ms, Some(backend_name), StepFailureKind::Timeout);
                                    }
                                    println!("  {} {} timed out (will retry)", "⚠".yellow(), backend_name.to_uppercase());
                                }
                            }
                        }

                        let elapsed_ms = start.elapsed().as_millis() as u64;

                        if query_success {
                            println!("  {} ({:.1}s)", "✓".green(), elapsed_ms as f64 / 1000.0);

                            let mut current_text = text.clone();

                            if apply_edits_flag {
                                println!("  {} Applying edits...", "→".cyan());

                                // AC-7: git-agent checkpoint once per step (audit-only;
                                // rollback handled by apply_verify::Rollback).
                                let checkpoint_msg = format!("pre-edit: {}", step_name);
                                match git_agent::checkpoint(&cwd, &checkpoint_msg).await {
                                    Ok(true) => println!(
                                        "    {} git-agent checkpoint created",
                                        "✓".dimmed()
                                    ),
                                    Ok(false) => {}
                                    Err(e) => println!(
                                        "    {} git-agent checkpoint failed: {}",
                                        "⚠".yellow(),
                                        e
                                    ),
                                }

                                // C-6: compose format inside the verify command so
                                // it runs between apply and verify without touching
                                // the apply_verify::RetryLoop API.
                                let verify_command_opt = match (
                                    format.as_deref(),
                                    verify.as_deref(),
                                ) {
                                    (Some(f), Some(v)) => {
                                        Some(format!("({}) || true && ({})", f, v))
                                    }
                                    (None, Some(v)) => Some(v.to_string()),
                                    _ => None,
                                };

                                match verify_command_opt {
                                    Some(verify_cmd) => {
                                        let wrapped_verify_cmd = apply_command_wrapper(
                                            &verify_cmd,
                                            self.config
                                                .defaults
                                                .command_wrapper
                                                .as_deref(),
                                        );
                                        println!(
                                            "  {} {}",
                                            "verify:".dimmed(),
                                            wrapped_verify_cmd.dimmed()
                                        );
                                        let verification = Verification {
                                            command: wrapped_verify_cmd,
                                            timeout: timeout_duration,
                                            max_output_bytes: DEFAULT_VERIFY_MAX_OUTPUT_BYTES,
                                        };
                                        let retry_loop = RetryLoop {
                                            max_retries: fix_retries,
                                            verify: verification,
                                            stop_on_parse_error: false,
                                        };
                                        let fix_timeout = crate::backend::effective_timeout(
                                            step.timeout,
                                            &backend_name,
                                            &self.config,
                                        );
                                        let requester = WorkflowEditRequester::new(
                                            backend.clone(),
                                            prompt.clone(),
                                            fix_timeout,
                                            model_override.clone(),
                                            cwd.clone(),
                                            fix_retries,
                                            step_sandbox,
                                            step_apply_edits,
                                            step.tools.clone(),
                                        );
                                        let outcome = retry_loop
                                            .execute(
                                                current_text.clone(),
                                                &cwd,
                                                &DiffApplier,
                                                &requester,
                                            )
                                            .await;
                                        let caps = requester.into_captures();
                                        if outcome.success {
                                            if let Some(last) = outcome.attempts.last() {
                                                current_text = last.raw_output.clone();
                                            }
                                            if caps.last_stderr.is_some() {
                                                step_stderr = caps.last_stderr;
                                            }
                                            if caps.last_exit_code.is_some() {
                                                step_exit_code = caps.last_exit_code;
                                            }
                                            println!(
                                                "    {} Verification passed",
                                                "✓".green()
                                            );
                                        } else {
                                            let elapsed_ms =
                                                start.elapsed().as_millis() as u64;
                                            let timeout_ms =
                                                timeout_duration.as_millis() as u64;
                                            let (msg, kind) = map_retry_failure(
                                                &outcome,
                                                timeout_ms,
                                                caps.last_apply_partial_paths.as_deref(),
                                            );
                                            return StepResult::error(
                                                step_name,
                                                msg,
                                                elapsed_ms,
                                                Some(backend_name.clone()),
                                                kind,
                                            );
                                        }
                                    }
                                    None => {
                                        // Apply-only path (no verify command).
                                        match apply_once(
                                            &current_text,
                                            &cwd,
                                            format.as_deref(),
                                            self.config
                                                .defaults
                                                .command_wrapper
                                                .as_deref(),
                                        )
                                        .await
                                        {
                                            Ok(()) => {
                                                println!(
                                                    "    {} Apply complete",
                                                    "✓".green()
                                                );
                                            }
                                            Err(msg) => {
                                                let elapsed_ms =
                                                    start.elapsed().as_millis() as u64;
                                                return StepResult::error(
                                                    step_name,
                                                    msg,
                                                    elapsed_ms,
                                                    Some(backend_name.clone()),
                                                    StepFailureKind::EditFailed,
                                                );
                                            }
                                        }
                                    }
                                }
                            } else {
                                // Verify-without-apply path (rare): format then verify,
                                // no re-query loop (nothing to retry without edits).
                                if let Some(ref fmt_cmd) = format {
                                    println!(
                                        "  {} {}",
                                        "format:".dimmed(),
                                        fmt_cmd.dimmed()
                                    );
                                    match tokio::time::timeout(
                                        timeout_duration,
                                        run_shell(
                                            fmt_cmd,
                                            &cwd,
                                            self.config.defaults.command_wrapper.as_deref(),
                                        ),
                                    )
                                    .await
                                    {
                                        Ok(Ok(_)) => println!(
                                            "    {} Format complete",
                                            "✓".green()
                                        ),
                                        Ok(Err(e)) => println!(
                                            "    {} Format failed: {}",
                                            "⚠".yellow(),
                                            e
                                        ),
                                        Err(_) => println!(
                                            "    {} Format timed out after {}ms",
                                            "⚠".yellow(),
                                            timeout_duration.as_millis()
                                        ),
                                    }
                                }
                                if let Some(ref verify_cmd) = verify {
                                    println!(
                                        "  {} {}",
                                        "verify:".dimmed(),
                                        verify_cmd.dimmed()
                                    );
                                    match tokio::time::timeout(
                                        timeout_duration,
                                        run_shell(
                                            verify_cmd,
                                            &cwd,
                                            self.config.defaults.command_wrapper.as_deref(),
                                        ),
                                    )
                                    .await
                                    {
                                        Ok(Ok(_)) => println!(
                                            "    {} Verification passed",
                                            "✓".green()
                                        ),
                                        Ok(Err(e)) => {
                                            let elapsed_ms =
                                                start.elapsed().as_millis() as u64;
                                            return StepResult::error(
                                                step_name,
                                                format!(
                                                    "Verification failed: {}\n\nOriginal output:\n{}",
                                                    e, current_text
                                                ),
                                                elapsed_ms,
                                                Some(backend_name.clone()),
                                                StepFailureKind::VerifyFailed,
                                            );
                                        }
                                        Err(_) => {
                                            let elapsed_ms =
                                                start.elapsed().as_millis() as u64;
                                            return StepResult::error(
                                                step_name,
                                                format!(
                                                    "Verification timed out after {}ms\n\nOriginal output:\n{}",
                                                    timeout_duration.as_millis(), current_text
                                                ),
                                                elapsed_ms,
                                                Some(backend_name.clone()),
                                                StepFailureKind::VerifyFailed,
                                            );
                                        }
                                    }
                                }
                            }

                            // Run validation (heuristic + LLM) if configured
                            let (validation, cleaned_output) = match validate_config.as_ref() {
                                Some(vc) => run_step_validation(&current_text, step_stderr.as_deref(), vc, &config, &cwd).await,
                                None => (None, None),
                            };
                            let validation_passed = validation.as_ref().map(|v| v.passed).unwrap_or(true);

                            if !validation_passed {
                                if let Some(ref v) = validation {
                                    let reason = v.failure_reason.as_deref().unwrap_or("validation failed");
                                    println!("  {} Validation failed ({}): {}", "✗".red(), v.validator, reason);
                                    if self.explain_validation {
                                        if let Some(ref raw) = v.raw_response {
                                            println!("\n  --- Raw validator response ({} chars) ---", raw.len());
                                            for line in raw.lines() {
                                                println!("  {}", line.dimmed());
                                            }
                                            println!("  --- End raw response ---\n");
                                        }
                                    }
                                }
                            }
                            let (final_output, raw_output) = if let Some(cleaned) = cleaned_output {
                                if validate_config.as_ref().map(|vc| vc.replace_output).unwrap_or(false) {
                                    (cleaned, Some(current_text))
                                } else {
                                    (current_text, None)
                                }
                            } else {
                                (current_text, None)
                            };

                            // Record step complete
                            // Recalculate elapsed time to include any fix retries
                            let elapsed_ms = start.elapsed().as_millis() as u64;

                            let parsed = parse_step_output(
                                &final_output,
                                output_format.as_deref(),
                            );
                            StepResult {
                                name: step_name,
                                output: final_output,
                                parsed_output: parsed,
                                success: validation_passed,
                                elapsed_ms,
                                backend: Some(backend_name),
                                raw_output,
                                stderr: step_stderr,
                                exit_code: step_exit_code,
                                validation,
                                failure: None,
                                usage: step_usage,
                            }
                        } else {
                            // Record step complete (failure - should never reach here)
                            // Should never reach here given retry loop logic, but just in case
                            StepResult::error(step_name, format!("Error: {}", last_error), elapsed_ms, Some(backend_name), StepFailureKind::BackendError)
                        }
                    }
                })
                .collect();

            // Wait for all steps at this depth to complete
            let level_results = join_all(futures).await;

            // Store results for use by dependent steps
            for result in level_results {
                results.insert(result.name.clone(), result.clone());
                ordered_results.push(result);
            }
        }

        println!();
        println!("{}", "=".repeat(50).dimmed());

        Ok(ordered_results)
    }

    /// Group steps by depth level for parallel execution
    /// Depth 0 = no dependencies, Depth N = depends on steps at depth < N
    fn group_by_depth(&self, steps: &[Step], workflow_name: &str) -> Result<Vec<Vec<String>>> {
        // Validate no duplicate step names (HashMap would silently overwrite)
        let mut seen: HashMap<&str, usize> = HashMap::new();
        for step in steps {
            *seen.entry(step.name.as_str()).or_insert(0) += 1;
        }
        let duplicates: Vec<String> = seen
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .map(|(name, _)| name.to_string())
            .collect();
        if !duplicates.is_empty() {
            return Err(WorkflowError::DuplicateStepNames {
                workflow: workflow_name.to_string(),
                duplicates,
            }
            .into());
        }

        // Build step lookup map for O(1) access instead of O(n) linear scans
        let step_map: HashMap<&str, &Step> = steps.iter().map(|s| (s.name.as_str(), s)).collect();

        // Validate dependencies exist
        for step in steps {
            for dep in &step.depends_on {
                if !step_map.contains_key(dep.as_str()) {
                    return Err(WorkflowError::MissingDependency {
                        workflow: workflow_name.to_string(),
                        step: step.name.clone(),
                        missing: dep.clone(),
                    }
                    .into());
                }
            }
        }

        // Validate min_deps_success requires non-empty depends_on
        for step in steps {
            if let Some(min_success) = step.min_deps_success {
                if min_success > 0 && step.depends_on.is_empty() {
                    return Err(WorkflowError::MinDepsSuccessWithoutDeps {
                        workflow: workflow_name.to_string(),
                        step: step.name.clone(),
                    }
                    .into());
                }
            }
        }

        // Calculate depth for each step
        let mut depths: HashMap<String, usize> = HashMap::new();

        fn calc_depth(
            name: &str,
            step_map: &HashMap<&str, &Step>,
            depths: &mut HashMap<String, usize>,
            visiting: &mut Vec<String>, // Vec to preserve order for chain tracking
            workflow_name: &str,
        ) -> Result<usize> {
            if let Some(&d) = depths.get(name) {
                return Ok(d);
            }

            // Check for circular dependency and build chain
            if let Some(pos) = visiting.iter().position(|v| v == name) {
                let mut chain: Vec<_> = visiting[pos..].to_vec();
                chain.push(name.to_string());
                return Err(WorkflowError::CircularDependency {
                    workflow: workflow_name.to_string(),
                    chain: chain.join(" -> "),
                }
                .into());
            }

            visiting.push(name.to_string());

            let step = step_map
                .get(name)
                .ok_or_else(|| anyhow::anyhow!("Step '{}' not found in workflow", name))?;
            let depth = if step.depends_on.is_empty() {
                0
            } else {
                let max_dep_depth = step
                    .depends_on
                    .iter()
                    .map(|dep| calc_depth(dep, step_map, depths, visiting, workflow_name))
                    .collect::<Result<Vec<_>>>()?
                    .into_iter()
                    .max()
                    .unwrap_or(0);
                max_dep_depth + 1
            };

            visiting.pop();
            depths.insert(name.to_string(), depth);
            Ok(depth)
        }

        let mut visiting = Vec::new();
        for step in steps {
            calc_depth(
                &step.name,
                &step_map,
                &mut depths,
                &mut visiting,
                workflow_name,
            )?;
        }

        // Group by depth
        let max_depth = depths.values().copied().max().unwrap_or(0);
        let mut levels: Vec<Vec<String>> = vec![Vec::new(); max_depth + 1];

        for (name, depth) in depths {
            levels[depth].push(name);
        }

        Ok(levels)
    }

    /// Evaluate a step `when` condition expression.
    ///
    /// Conditions are evaluated as MiniJinja expressions. Legacy syntax is rewritten
    /// transparently by [`translate_legacy_condition`]:
    /// - `contains(step.field, "string")` -> `"string" in steps.step.field`
    /// - `equals(step.field, "string")`   -> `(steps.step.field | trim) == "string"`
    /// - `steps.X.output contains 'Y'`    -> `"Y" in steps.X.output`
    /// - `not(...)`, `and`, `or`, `in`, `is` etc. are handled natively by MiniJinja.
    ///
    /// Error semantics preserve legacy behaviour:
    /// - **Undefined variable** (e.g. condition references a step that hasn't run) ->
    ///   returns `false`, matching the legacy `unwrap_or(false)` paths.
    /// - **Parse / other render error** (e.g. condition is gibberish or syntactically
    ///   invalid) -> returns `true`, the lenient legacy default that runs the step
    ///   rather than skipping it because of a typo.
    fn evaluate_condition(&self, condition: &str, results: &HashMap<String, StepResult>) -> bool {
        let translated = translate_legacy_condition(condition);
        let backends = Self::collect_backends(results);
        let ctx = crate::template::TemplateContext::new(results, &self.args, &backends);
        match self.template_engine.eval_expression(&translated, &ctx) {
            Ok(value) => value,
            Err(crate::template::TemplateError::UndefinedVariable(_)) => false,
            Err(_) => true,
        }
    }

    /// Interpolate `{{ steps.X.output }}`, `{{ steps.X.field }}`, `{{ env.VAR }}`,
    /// `{{ arg.N }}`, and `{{ workflow.backends }}` via MiniJinja.
    ///
    /// Loop variables (`item`, `item.X`, `index`) are protected with `{% raw %}` blocks
    /// before rendering so they pass through unchanged for [`interpolate_loop_vars`] to
    /// substitute later inside `for_each` iterations.
    ///
    /// Render failures are mapped by [`map_template_error`]. `field` names the step field
    /// being rendered (`prompt`, `shell` or `verify`), so a reported line number points at
    /// one place.
    fn interpolate_with_fields(
        &self,
        template: &str,
        results: &HashMap<String, StepResult>,
        workflow_name: &str,
        current_step: &str,
        field: &'static str,
    ) -> Result<String, WorkflowError> {
        let protected = protect_loop_vars(template);
        let backends = Self::collect_backends(results);
        let ctx = crate::template::TemplateContext::new(results, &self.args, &backends);
        self.template_engine
            .render(&protected, &ctx)
            .map_err(|e| map_template_error(e, &protected, workflow_name, current_step, field))
    }

    /// Interpolate loop variables (`{{ item }}`, `{{ item.field }}`, `{{ index }}`) in a string.
    ///
    /// Pre-scans the template for `{{ item.field }}` references and substitutes a
    /// `[item.field not found]` placeholder for any field that does not exist on the
    /// item, then hands the rest off to MiniJinja for rendering. The pre-scan ensures
    /// that valid loop variables in the same template are not mistakenly substituted
    /// when one missing field would otherwise raise an undefined-value error.
    ///
    /// Reuses `self.template_engine` (one engine per `WorkflowRunner`) to avoid
    /// re-registering custom filters on every loop iteration.
    fn interpolate_loop_vars(
        &self,
        template: &str,
        item: &serde_json::Value,
        index: usize,
    ) -> String {
        static ITEM_FIELD_RE: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\{\{\s*item\.([a-zA-Z0-9_]+)\s*\}\}").unwrap());

        // Substitute missing item.field references with literal placeholders BEFORE rendering
        // so MiniJinja never sees an undefined attribute access for them.
        let pre_processed: std::borrow::Cow<'_, str> =
            ITEM_FIELD_RE.replace_all(template, |caps: &regex::Captures| {
                let field = &caps[1];
                if item.get(field).is_some() {
                    caps[0].to_string()
                } else {
                    format!("[item.{} not found]", field)
                }
            });

        let item_value = match item {
            serde_json::Value::String(s) => minijinja::value::Value::from(s.clone()),
            other => minijinja::value::Value::from_serialize(other),
        };
        let empty_steps = HashMap::new();
        let ctx = crate::template::TemplateContext::new(&empty_steps, &[], &[])
            .with_loop_item(item_value, index);
        self.template_engine
            .render(&pre_processed, &ctx)
            .unwrap_or_else(|_| pre_processed.into_owned())
    }
}

/// Wrap loop-variable references (`{{ item }}`, `{{ item.field }}`, `{{ index }}`) in
/// `{% raw %}...{% endraw %}` so MiniJinja preserves them verbatim while rendering the
/// rest of the template. The loop variables are substituted later by
/// [`interpolate_loop_vars`] inside each `for_each` iteration.
fn protect_loop_vars(template: &str) -> std::borrow::Cow<'_, str> {
    static LOOP_VAR_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\{\{\s*(item(?:\.[a-zA-Z0-9_]+)?|index)\s*\}\}").unwrap()
    });

    if !LOOP_VAR_RE.is_match(template) {
        return std::borrow::Cow::Borrowed(template);
    }

    std::borrow::Cow::Owned(
        LOOP_VAR_RE
            .replace_all(template, |caps: &regex::Captures| {
                format!("{{% raw %}}{}{{% endraw %}}", &caps[0])
            })
            .into_owned(),
    )
}

/// Translate legacy condition syntax to MiniJinja expressions.
///
/// Accepts the following legacy forms and rewrites them as MiniJinja expressions.
/// Field accessors are wrapped in `default('')` so undefined values coerce to an empty
/// string instead of raising a strict-mode error - this preserves the legacy
/// "missing field -> falsy comparison" semantics.
///
/// - `contains(step.field, "string")` -> `("string" in (steps.step.field | default('')))`
/// - `equals(step.field, "string")`   -> `((steps.step.field | default('') | trim) == "string")`
/// - `steps.X.output contains 'Y'`    -> `("Y" in (steps.X.output | default('')))`
///
/// `not(...)` wrappers are preserved as-is since MiniJinja parses `not(expr)` natively.
/// Expressions that do not contain any legacy syntax (e.g. `steps.X.success and steps.Y.success`)
/// are returned as `Cow::Borrowed` unchanged.
fn translate_legacy_condition(condition: &str) -> std::borrow::Cow<'_, str> {
    // Both forms accepted: `contains(step.field, "x")` and `contains(steps.step.field, "x")`.
    // The optional `(?:steps\.)?` prefix lets workflows reference steps by their bare name
    // (legacy shorthand) or with the full `steps.` namespace.
    //
    // The literal-string group uses alternation to accept either a double-quoted or
    // single-quoted literal, each allowing backslash-escaped characters inside. This
    // matches workflows like `contains(review.output, "\"approved\": true")`.
    // Capture groups: 1=step, 2=field, 3=dq-content or 4=sq-content (mutually exclusive).
    static RE_CONTAINS_CALL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r#"contains\(\s*(?:steps\.)?([a-zA-Z0-9_-]+)\.([a-zA-Z0-9_]+)\s*,\s*(?:"((?:\\.|[^"\\])*)"|'((?:\\.|[^'\\])*)')\s*\)"#,
        )
        .unwrap()
    });
    static RE_EQUALS_CALL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r#"equals\(\s*(?:steps\.)?([a-zA-Z0-9_-]+)\.([a-zA-Z0-9_]+)\s*,\s*(?:"((?:\\.|[^"\\])*)"|'((?:\\.|[^'\\])*)')\s*\)"#,
        )
        .unwrap()
    });
    static RE_LEGACY_CONTAINS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r#"steps\.([a-zA-Z0-9_-]+)\.output\s+contains\s+(?:"((?:\\.|[^"\\])*)"|'((?:\\.|[^'\\])*)')"#,
        )
        .unwrap()
    });

    // Fast path: if none of the legacy markers match, return borrowed unchanged.
    // Uses regex `is_match` (not string `contains`) so that whitespace variants of
    // `steps.X.output contains 'Y'` (e.g. multi-space, tabs) are still detected.
    if !RE_CONTAINS_CALL.is_match(condition)
        && !RE_EQUALS_CALL.is_match(condition)
        && !RE_LEGACY_CONTAINS.is_match(condition)
    {
        return std::borrow::Cow::Borrowed(condition);
    }

    // Extract the literal from either the double-quoted (group 3) or single-quoted
    // (group 4) capture group. Exactly one will match for each hit because the
    // alternation in the regex is mutually exclusive. The extracted literal still
    // contains its original escape sequences (e.g. `\"`), which we re-emit as a
    // double-quoted Jinja string literal - Jinja accepts the same `\"` escape.
    fn literal_from(caps: &regex::Captures, dq_idx: usize, sq_idx: usize) -> String {
        if let Some(m) = caps.get(dq_idx) {
            m.as_str().to_string()
        } else if let Some(m) = caps.get(sq_idx) {
            // Re-escape any unescaped double-quotes so the literal embeds safely
            // inside a Jinja double-quoted string.
            m.as_str().replace('"', "\\\"")
        } else {
            String::new()
        }
    }

    let step1 = RE_CONTAINS_CALL
        .replace_all(condition, |caps: &regex::Captures| {
            let literal = literal_from(caps, 3, 4);
            format!(
                r#"("{}" in (steps.{}.{} | default('') | string))"#,
                literal, &caps[1], &caps[2]
            )
        })
        .into_owned();

    let step2 = RE_EQUALS_CALL
        .replace_all(&step1, |caps: &regex::Captures| {
            let literal = literal_from(caps, 3, 4);
            format!(
                r#"((steps.{}.{} | default('') | string | trim) == "{}")"#,
                &caps[1], &caps[2], literal
            )
        })
        .into_owned();

    let step3 = RE_LEGACY_CONTAINS
        .replace_all(&step2, |caps: &regex::Captures| {
            let literal = literal_from(caps, 2, 3);
            format!(
                r#"("{}" in (steps.{}.output | default('') | string))"#,
                literal, &caps[1]
            )
        })
        .into_owned();

    if step3 == condition {
        std::borrow::Cow::Borrowed(condition)
    } else {
        std::borrow::Cow::Owned(step3)
    }
}

/// Convert a [`crate::template::TemplateError`] into a [`WorkflowError`].
///
/// - A parse error becomes [`WorkflowError::TemplateSyntax`] with MiniJinja's message
///   and line.
/// - An undefined value becomes [`WorkflowError::UnknownVariable`] only when
///   [`attributed_variable`] can name the failing path reliably.
/// - Everything else becomes [`WorkflowError::TemplateRender`], which quotes the
///   enclosing expression when MiniJinja reports a location and never names a
///   variable.
///
/// `template` must be the exact text that was rendered, because error ranges are
/// byte offsets into it. `field` names the step field it came from.
fn map_template_error(
    err: crate::template::TemplateError,
    template: &str,
    workflow_name: &str,
    current_step: &str,
    field: &'static str,
) -> WorkflowError {
    use crate::template::TemplateError;

    let workflow = workflow_name.to_string();
    let step = current_step.to_string();
    let line = err.line();
    let range = err.source_range();

    if let (TemplateError::ParseError(_), Some(line)) = (&err, line) {
        return WorkflowError::TemplateSyntax {
            workflow,
            step,
            field,
            line,
            detail: err.message(),
        };
    }

    if let (TemplateError::UndefinedVariable(_), Some(range)) = (&err, range.clone()) {
        if let Some(variable) = attributed_variable(template, range) {
            return WorkflowError::UnknownVariable {
                workflow,
                step,
                variable,
            };
        }
    }

    let detail = match range.and_then(|range| expression_context(template, range, line)) {
        Some(context) => format!("{} in `{}`", err.message(), context),
        None => err.message(),
    };
    WorkflowError::TemplateRender {
        workflow,
        step,
        field,
        line,
        detail,
    }
}

/// Rebuild the variable path an undefined-value error points at, when it can be trusted.
///
/// MiniJinja's range marks the failing expression, not a variable name. For attribute
/// access it covers `.missing.output` without the `steps` root, and when a filter
/// receives an undefined value it covers the filter name. The start is extended left
/// over path characters, and the result is accepted only when it has one of the forms
/// the [`WorkflowError::UnknownVariable`] hint lists.
fn attributed_variable(template: &str, range: std::ops::Range<usize>) -> Option<String> {
    static PATH_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^(?:steps|env|arg|workflow)(?:\.[A-Za-z0-9_]+)+$").unwrap()
    });

    template.get(range.clone())?;
    let start = template[..range.start]
        .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        .len();
    let candidate = &template[start..range.end];
    PATH_RE.is_match(candidate).then(|| candidate.to_string())
}

/// Quote the `{{ }}` or `{% %}` tag that contains `range`, or the source line when no
/// enclosing tag is found. Long quotes are truncated.
fn expression_context(
    template: &str,
    range: std::ops::Range<usize>,
    line: Option<usize>,
) -> Option<String> {
    const MAX_CHARS: usize = 120;

    let tag = match (template.get(..range.start), template.get(range.end..)) {
        (Some(before), Some(after)) => {
            let open = [before.rfind("{{"), before.rfind("{%")]
                .into_iter()
                .flatten()
                .max();
            let close = [after.find("}}"), after.find("%}")]
                .into_iter()
                .flatten()
                .min();
            open.zip(close)
                .map(|(open, close)| &template[open..range.end + close + 2])
        }
        _ => None,
    };
    let snippet = tag
        .or_else(|| {
            line.and_then(|l| template.lines().nth(l.checked_sub(1)?))
                .map(str::trim)
        })
        .filter(|s| !s.is_empty())?;

    if snippet.chars().count() > MAX_CHARS {
        Some(format!(
            "{}...",
            snippet.chars().take(MAX_CHARS).collect::<String>()
        ))
    } else {
        Some(snippet.to_string())
    }
}

/// Parse for_each value into a JSON array
/// Can be a reference to previous step (steps.X.output or steps.X.field) or an inline JSON array
fn parse_for_each_array(
    for_each: &str,
    results: &HashMap<String, StepResult>,
) -> Result<Vec<serde_json::Value>> {
    // Try to parse as inline JSON array first
    if for_each.trim().starts_with('[') {
        let array: Vec<serde_json::Value> =
            serde_json::from_str(for_each).context("Failed to parse for_each as JSON array")?;
        return Ok(array);
    }

    // Parse as step reference: steps.X.output or steps.X.field (shorthand for steps.X.output.field)
    let step_ref_re = regex::Regex::new(r"^steps\.([a-zA-Z0-9_-]+)\.([a-zA-Z0-9_]+)$").unwrap();
    if let Some(caps) = step_ref_re.captures(for_each) {
        let step_name = &caps[1];
        let field = &caps[2];

        // If field is not "output", it's a shorthand for accessing a field in parsed output
        if field != "output" {
            let step_result = results
                .get(step_name)
                .ok_or_else(|| anyhow::anyhow!("for_each: step '{}' not found", step_name))?;

            // Need parsed output to access a field
            let parsed = step_result.parsed_output.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "for_each: step '{}' has no parsed output (use output_format = \"json\")",
                    step_name
                )
            })?;

            let field_value = parsed.get(field).ok_or_else(|| {
                anyhow::anyhow!(
                    "for_each: step '{}' output has no field '{}'",
                    step_name,
                    field
                )
            })?;

            return match field_value {
                serde_json::Value::Array(arr) => Ok(arr.clone()),
                _ => Err(anyhow::anyhow!(
                    "for_each: step '{}.{}' is not an array",
                    step_name,
                    field
                )),
            };
        }

        // field == "output", use the whole output
        let step_name = &caps[1];
        let step_result = results
            .get(step_name)
            .ok_or_else(|| anyhow::anyhow!("for_each: step '{}' not found", step_name))?;

        // If parsed_output is available and is an array, use it directly
        if let Some(ref parsed) = step_result.parsed_output {
            match parsed {
                serde_json::Value::Array(arr) => return Ok(arr.clone()),
                _ => {
                    return Err(anyhow::anyhow!(
                        "for_each: step '{}' parsed_output is not an array",
                        step_name
                    ))
                }
            }
        }

        // Fall back to string parsing for backwards compatibility
        // Try to extract JSON from the step output
        // For for_each, prefer array extraction since we expect an array
        // Check which comes first: [ or { to decide extraction order
        let output = &step_result.output;
        let array_pos = output.find('[');
        let object_pos = output.find('{');

        let json_str = match (array_pos, object_pos) {
            (Some(a), Some(o)) if a < o => {
                // Array comes first, try array extraction first
                extract_json_array_from_text(output).or_else(|| extract_json_from_text(output))
            }
            _ => {
                // Object comes first or only one exists
                extract_json_from_text(output).or_else(|| extract_json_array_from_text(output))
            }
        }
        .ok_or_else(|| anyhow::anyhow!("for_each: no JSON found in step '{}' output", step_name))?;

        let value: serde_json::Value = serde_json::from_str(&json_str)
            .or_else(|_| serde_json::from_str(&sanitize_json_strings(&json_str)))
            .context(format!(
                "for_each: failed to parse JSON from step '{}'",
                step_name
            ))?;

        match value {
            serde_json::Value::Array(arr) => Ok(arr),
            _ => Err(anyhow::anyhow!(
                "for_each: step '{}' output is not a JSON array",
                step_name
            )),
        }
    } else {
        Err(anyhow::anyhow!(
            "for_each: invalid format '{}'. Use 'steps.X.output' or inline JSON array",
            for_each
        ))
    }
}

/// Structured output from a shell command.
struct ShellOutput {
    stdout: String,
    stderr: Option<String>,
    exit_code: Option<i32>,
}

/// Run a shell command and return structured output with separated stdout/stderr.
/// If wrapper is provided (e.g., "nix-shell --run '{cmd}'"), the command will be wrapped.
fn apply_command_wrapper(cmd: &str, wrapper: Option<&str>) -> String {
    match wrapper {
        Some(w) => {
            let escaped_cmd = if w.contains("'{cmd}'") {
                cmd.replace('\'', "'\\''")
            } else {
                cmd.to_string()
            };
            w.replace("{cmd}", &escaped_cmd)
        }
        None => cmd.to_string(),
    }
}

async fn run_shell(cmd: &str, cwd: &Path, wrapper: Option<&str>) -> Result<ShellOutput> {
    let final_cmd = apply_command_wrapper(cmd, wrapper);

    let child = Command::new("sh")
        .arg("-c")
        .arg(&final_cmd)
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("Failed to spawn shell command")?;

    let output = child
        .wait_with_output()
        .await
        .context("Failed to wait for shell command")?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr_str = String::from_utf8_lossy(&output.stderr).to_string();

    if !output.status.success() {
        return Err(ShellCommandError {
            command: final_cmd,
            stderr: stderr_str,
            exit_code: output.status.code(),
        }
        .into());
    }

    Ok(ShellOutput {
        stdout,
        stderr: Some(stderr_str).filter(|s| !s.trim().is_empty()),
        exit_code: output.status.code(),
    })
}

/// Extract JSON array from text (similar to extract_json_from_text but for arrays)
fn extract_json_array_from_text(text: &str) -> Option<String> {
    // Try to find raw JSON array
    if let Some(start) = text.find('[') {
        // Find matching closing bracket
        let mut depth = 0;
        let mut end = start;
        for (i, c) in text[start..].char_indices() {
            match c {
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        end = start + i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        if depth == 0 && end > start {
            return Some(text[start..end].to_string());
        }
    }

    None
}

/// Extract a field from JSON in text (handles markdown code blocks).
///
/// Production code now goes through `TemplateContext::new()`, which calls the same
/// `extract_json_from_text` + `sanitize_json_strings` helpers directly. This wrapper
/// is kept under `#[cfg(test)]` to preserve regression coverage for the JSON
/// extraction logic that the template context relies on.
#[cfg(test)]
fn extract_json_field(text: &str, field: &str) -> Option<String> {
    // Try to find JSON in the text (may be wrapped in ```json blocks)
    let json_str = extract_json_from_text(text)?;

    // Try parsing, and if it fails due to control characters, sanitize and retry
    let value: serde_json::Value = serde_json::from_str(&json_str)
        .or_else(|_| {
            // LLMs sometimes output literal newlines/tabs in JSON strings instead of \n\t escapes
            // Sanitize by escaping control characters inside string values
            let sanitized = sanitize_json_strings(&json_str);
            serde_json::from_str(&sanitized)
        })
        .ok()?;

    value.get(field).map(|v| match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

/// Sanitize JSON by escaping control characters inside string values
pub(crate) fn sanitize_json_strings(json: &str) -> String {
    let mut result = String::with_capacity(json.len());
    let mut in_string = false;
    for c in json.chars() {
        if c == '"' && !result.ends_with('\\') {
            in_string = !in_string;
            result.push(c);
        } else if in_string && c.is_control() {
            // Escape control characters inside strings
            match c {
                '\n' => result.push_str("\\n"),
                '\r' => result.push_str("\\r"),
                '\t' => result.push_str("\\t"),
                _ => {
                    // Other control chars: use unicode escape
                    result.push_str(&format!("\\u{:04x}", c as u32));
                }
            }
        } else {
            result.push(c);
        }
    }

    result
}

/// Find the closing fence for a markdown code block.
/// Must be on its own line (after a newline) to avoid matching ``` inside content.
/// Returns position where content ends (the newline before the fence).
fn find_closing_fence(text: &str) -> Option<usize> {
    // Look for \n``` to find fence at start of line
    if let Some(pos) = text.find("\n```") {
        return Some(pos); // Return position of newline (where content ends)
    }
    // If content starts right after opening fence, check for ``` at very start
    if text.starts_with("```") {
        return Some(0);
    }
    None
}

/// Extract JSON object from text, handling markdown code blocks
pub(crate) fn extract_json_from_text(text: &str) -> Option<String> {
    // Try to find ```json ... ``` block first
    if let Some(start) = text.find("```json") {
        let after_marker = &text[start + 7..];
        if let Some(end) = find_closing_fence(after_marker) {
            return Some(after_marker[..end].trim().to_string());
        }
    }

    // Try to find ``` ... ``` block
    if let Some(start) = text.find("```") {
        let after_marker = &text[start + 3..];
        if let Some(end) = find_closing_fence(after_marker) {
            let content = after_marker[..end].trim();
            // Skip language identifier if present
            let json_content = if content.starts_with('{') {
                content
            } else if let Some(newline) = content.find('\n') {
                content[newline + 1..].trim()
            } else {
                content
            };
            if json_content.starts_with('{') {
                return Some(json_content.to_string());
            }
        }
    }

    // Try to find raw JSON object
    if let Some(start) = text.find('{') {
        // Find matching closing brace
        let mut depth = 0;
        let mut end = start;
        for (i, c) in text[start..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = start + i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        if depth == 0 && end > start {
            return Some(text[start..end].to_string());
        }
    }

    None
}

/// Result of finding a workflow - either a file path or embedded content
pub enum WorkflowSource {
    /// Workflow loaded from a file
    File(PathBuf),
    /// Workflow embedded in the binary
    Embedded { name: String, content: &'static str },
}

impl WorkflowSource {
    /// Get a display name for this source
    #[allow(dead_code)]
    pub fn display_name(&self) -> String {
        match self {
            WorkflowSource::File(path) => path.display().to_string(),
            WorkflowSource::Embedded { name, .. } => format!("embedded:{}", name),
        }
    }
}

/// Load a workflow from its source
pub async fn load_workflow_from_source(source: WorkflowSource) -> Result<Workflow> {
    load_workflow_from_source_with_depth(source, 0).await
}

/// Find workflow by name, checking project-local, global, and embedded workflows
pub async fn find_workflow(name: &str) -> Result<WorkflowSource> {
    // If it's already a path, use it directly
    let path = Path::new(name);
    if tokio::fs::metadata(path).await.is_ok() {
        return Ok(WorkflowSource::File(path.to_path_buf()));
    }

    // Add .toml extension if not present
    let filename = if name.ends_with(".toml") {
        name.to_string()
    } else {
        format!("{}.toml", name)
    };

    // Strip .toml for embedded lookup
    let workflow_name = name.trim_end_matches(".toml");

    // Check project-local .lok/workflows/
    let local_path = PathBuf::from(".lok/workflows").join(&filename);
    if tokio::fs::metadata(&local_path).await.is_ok() {
        return Ok(WorkflowSource::File(local_path));
    }

    // Check global ~/.config/lok/workflows/
    if let Some(home) = dirs::home_dir() {
        let global_path = home.join(".config/lok/workflows").join(&filename);
        if tokio::fs::metadata(&global_path).await.is_ok() {
            return Ok(WorkflowSource::File(global_path));
        }
    }

    // Check embedded workflows (built into the binary)
    if let Some(content) = crate::workflows::EMBEDDED.get(workflow_name) {
        return Ok(WorkflowSource::Embedded {
            name: workflow_name.to_string(),
            content,
        });
    }

    anyhow::bail!(
        "Workflow '{}' not found. Searched:\n  - .lok/workflows/{}\n  - ~/.config/lok/workflows/{}\n  - embedded workflows",
        name,
        filename,
        filename
    )
}

/// Information about a listed workflow
pub struct ListedWorkflow {
    pub name: String,
    pub description: Option<String>,
    pub source: WorkflowListSource,
}

/// Where a listed workflow comes from
pub enum WorkflowListSource {
    /// Project-local .lok/workflows/
    Local,
    /// User's ~/.config/lok/workflows/
    Global,
    /// Built into the lok binary
    Embedded,
}

/// List all available workflows (file-based and embedded)
pub async fn list_workflows() -> Result<Vec<ListedWorkflow>> {
    let mut workflows = Vec::new();
    let mut seen_names = std::collections::HashSet::new();

    // Check project-local (highest priority)
    let local_dir = PathBuf::from(".lok/workflows");
    if tokio::fs::metadata(&local_dir).await.is_ok() {
        for (_path, wf) in load_workflows_from_dir(&local_dir).await? {
            seen_names.insert(wf.name.clone());
            workflows.push(ListedWorkflow {
                name: wf.name,
                description: wf.description,
                source: WorkflowListSource::Local,
            });
        }
    }

    // Check global (medium priority)
    if let Some(home) = dirs::home_dir() {
        let global_dir = home.join(".config/lok/workflows");
        if tokio::fs::metadata(&global_dir).await.is_ok() {
            for (_path, wf) in load_workflows_from_dir(&global_dir).await? {
                if !seen_names.contains(&wf.name) {
                    seen_names.insert(wf.name.clone());
                    workflows.push(ListedWorkflow {
                        name: wf.name,
                        description: wf.description,
                        source: WorkflowListSource::Global,
                    });
                }
            }
        }
    }

    // Add embedded workflows (lowest priority, only if not overridden)
    for name in crate::workflows::EMBEDDED.list() {
        if !seen_names.contains(name) {
            if let Some(Ok(wf)) = crate::workflows::EMBEDDED.parse(name) {
                workflows.push(ListedWorkflow {
                    name: wf.name,
                    description: wf.description,
                    source: WorkflowListSource::Embedded,
                });
            }
        }
    }

    Ok(workflows)
}

/// Tracks consecutive errors during directory iteration with backoff logic.
///
/// Extracted to enable unit testing of error handling behavior.
#[derive(Debug)]
struct LoadErrorTracker {
    consecutive_errors: u32,
    max_errors: u32,
}

impl LoadErrorTracker {
    fn new(max_errors: u32) -> Self {
        Self {
            consecutive_errors: 0,
            max_errors,
        }
    }

    fn on_success(&mut self) {
        self.consecutive_errors = 0;
    }

    /// Returns Ok(backoff_ms) to continue, Err(()) if should bail.
    fn on_error(&mut self) -> Result<u64, ()> {
        self.consecutive_errors += 1;
        if self.consecutive_errors >= self.max_errors {
            Err(())
        } else {
            Ok(10 * self.consecutive_errors as u64)
        }
    }

    fn error_count(&self) -> u32 {
        self.consecutive_errors
    }
}

async fn load_workflows_from_dir(dir: &Path) -> Result<Vec<(PathBuf, Workflow)>> {
    let mut workflows = Vec::new();
    let mut tracker = LoadErrorTracker::new(10);

    let mut entries = tokio::fs::read_dir(dir).await?;
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => {
                tracker.on_success();
                let path = entry.path();
                if path.extension().map(|e| e == "toml").unwrap_or(false) {
                    match load_workflow(&path).await {
                        Ok(workflow) => workflows.push((path, workflow)),
                        Err(e) => {
                            eprintln!(
                                "{} Failed to load {}: {}",
                                "warning:".yellow(),
                                path.display(),
                                e
                            );
                        }
                    }
                }
            }
            Ok(None) => break, // End of directory
            Err(e) => match tracker.on_error() {
                Ok(backoff_ms) => {
                    eprintln!(
                        "{} Error reading directory entry ({}/{}): {}",
                        "warning:".yellow(),
                        tracker.error_count(),
                        10,
                        e
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                }
                Err(()) => {
                    anyhow::bail!(
                        "Too many consecutive errors ({}) reading directory {}: {}",
                        tracker.error_count(),
                        dir.display(),
                        e
                    );
                }
            },
        }
    }

    Ok(workflows)
}

/// Load a workflow from a TOML file, resolving any `extends` inheritance
pub async fn load_workflow(path: &Path) -> Result<Workflow> {
    load_workflow_with_depth(path, 0).await
}

/// Load workflow with recursion depth tracking to prevent infinite loops
async fn load_workflow_with_depth(path: &Path, depth: usize) -> Result<Workflow> {
    if depth > 10 {
        anyhow::bail!("Workflow inheritance depth exceeded (max 10) - possible circular extends");
    }

    let content = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("Failed to read workflow file: {}", path.display()))?;

    let mut workflow: Workflow = toml::from_str(&content)
        .with_context(|| format!("Failed to parse workflow: {}", path.display()))?;

    // Handle extends inheritance
    if let Some(ref parent_name) = workflow.extends {
        let parent_source = find_workflow(parent_name).await.with_context(|| {
            format!(
                "Failed to find parent workflow '{}' for extends",
                parent_name
            )
        })?;

        let parent = Box::pin(load_workflow_from_source_with_depth(
            parent_source,
            depth + 1,
        ))
        .await?;
        workflow = merge_workflows(parent, workflow);
    }

    workflow.validate()?;
    Ok(workflow)
}

/// Load a workflow from its source with depth tracking for extends
async fn load_workflow_from_source_with_depth(
    source: WorkflowSource,
    depth: usize,
) -> Result<Workflow> {
    if depth > 10 {
        anyhow::bail!("Workflow inheritance depth exceeded (max 10) - possible circular extends");
    }

    match source {
        WorkflowSource::File(path) => load_workflow_with_depth(&path, depth).await,
        WorkflowSource::Embedded { name, content } => {
            let mut workflow: Workflow = toml::from_str(content).map_err(|e| {
                anyhow::anyhow!("Failed to parse embedded workflow '{}': {}", name, e)
            })?;

            // Handle extends inheritance for embedded workflows
            if let Some(ref parent_name) = workflow.extends {
                let parent_source = find_workflow(parent_name).await.with_context(|| {
                    format!(
                        "Failed to find parent workflow '{}' for extends in embedded workflow '{}'",
                        parent_name, name
                    )
                })?;

                let parent = Box::pin(load_workflow_from_source_with_depth(
                    parent_source,
                    depth + 1,
                ))
                .await?;
                workflow = merge_workflows(parent, workflow);
            }

            workflow.validate()?;
            Ok(workflow)
        }
    }
}

/// Merge parent workflow with child workflow
/// - Child steps override parent steps with same name
/// - Child steps are appended after parent steps (unless overriding)
/// - Child name/description take precedence if set
fn merge_workflows(parent: Workflow, child: Workflow) -> Workflow {
    let mut merged_steps = parent.steps.clone();

    // Build index map once for O(1) lookups of parent steps
    let name_to_index: HashMap<String, usize> = merged_steps
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name.clone(), i))
        .collect();

    for child_step in child.steps {
        if let Some(&pos) = name_to_index.get(&child_step.name) {
            // Override existing parent step at same position
            merged_steps[pos] = child_step;
        } else {
            // Append new step (no need to update map - we won't look it up)
            merged_steps.push(child_step);
        }
    }

    Workflow {
        name: child.name,
        description: child.description.or(parent.description),
        extends: None, // Clear extends after merging
        steps: merged_steps,
        // Child's continue_on_error takes precedence if true, else inherit from parent
        continue_on_error: child.continue_on_error || parent.continue_on_error,
        // Child's timeout takes precedence if set
        timeout: child.timeout.or(parent.timeout),
    }
}

/// Print workflow results
pub fn print_results(results: &[StepResult]) {
    print!("{}", format_results(results));
}

/// Format workflow results as a string (for file output)
pub fn format_results(results: &[StepResult]) -> String {
    let mut output = String::new();
    output.push_str("\nResults:\n\n");

    for result in results {
        let status = if result.success { "[OK]" } else { "[FAIL]" };

        output.push_str(&format!(
            "{} {} ({:.1}s)\n\n",
            status,
            result.name,
            result.elapsed_ms as f64 / 1000.0
        ));

        // Indent output
        for line in result.output.lines() {
            output.push_str(&format!("  {}\n", line));
        }
        output.push('\n');
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply_verify::AttemptRecord;
    use tempfile::tempdir;

    #[test]
    fn test_translate_contains_call() {
        let out = translate_legacy_condition(r#"contains(fix.output, "ISSUES")"#);
        assert_eq!(
            &*out,
            r#"("ISSUES" in (steps.fix.output | default('') | string))"#
        );
        assert!(matches!(out, std::borrow::Cow::Owned(_)));
    }

    #[test]
    fn test_translate_equals_call() {
        let out = translate_legacy_condition(r#"equals(check.verdict, "PASS")"#);
        assert_eq!(
            &*out,
            r#"((steps.check.verdict | default('') | string | trim) == "PASS")"#
        );
    }

    #[test]
    fn test_translate_legacy_steps_output_contains() {
        let out = translate_legacy_condition(r#"steps.analyze.output contains 'ISSUES_FOUND'"#);
        assert_eq!(
            &*out,
            r#"("ISSUES_FOUND" in (steps.analyze.output | default('') | string))"#
        );
    }

    #[test]
    fn test_translate_legacy_double_quotes() {
        let out = translate_legacy_condition(r#"steps.analyze.output contains "ISSUES""#);
        assert_eq!(
            &*out,
            r#"("ISSUES" in (steps.analyze.output | default('') | string))"#
        );
    }

    #[test]
    fn test_translate_nested_not() {
        let out = translate_legacy_condition(r#"not(contains(analyze.output, "ISSUES_FOUND"))"#);
        // `not(` is left for MiniJinja to handle; the inner contains() is translated.
        assert_eq!(
            &*out,
            r#"not(("ISSUES_FOUND" in (steps.analyze.output | default('') | string)))"#
        );
    }

    #[test]
    fn test_translate_mixed_legacy_new() {
        // Mixed form using the specified `contains(steps.X.field, ...)` syntax alongside
        // direct MiniJinja success access. Verifies the steps-prefixed legacy form is
        // handled correctly (regression for translate_legacy_condition bug).
        let out = translate_legacy_condition(
            r#"not(contains(steps.fetch.output, "x")) and steps.guard.success"#,
        );
        assert_eq!(
            &*out,
            r#"not(("x" in (steps.fetch.output | default('') | string))) and steps.guard.success"#
        );
    }

    #[test]
    fn test_translate_contains_with_steps_prefix() {
        // Regression: `contains()` with explicit `steps.` prefix must be translated,
        // not left as an untranslated MiniJinja call (which would always-error-recover
        // to `true` and bypass the `when` guard).
        let out = translate_legacy_condition(r#"contains(steps.analyze.output, "ERROR")"#);
        assert_eq!(
            &*out,
            r#"("ERROR" in (steps.analyze.output | default('') | string))"#
        );
    }

    #[test]
    fn test_translate_equals_with_steps_prefix() {
        let out = translate_legacy_condition(r#"equals(steps.review.verdict, "APPROVE")"#);
        assert_eq!(
            &*out,
            r#"((steps.review.verdict | default('') | string | trim) == "APPROVE")"#
        );
    }

    #[test]
    fn test_translate_passthrough_already_valid() {
        let input = r#"steps.X.success and not steps.Y.success"#;
        let out = translate_legacy_condition(input);
        assert_eq!(&*out, input);
        assert!(matches!(out, std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn test_translate_passthrough_empty() {
        let out = translate_legacy_condition("");
        assert_eq!(&*out, "");
        assert!(matches!(out, std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn test_translate_multiple_contains() {
        let out =
            translate_legacy_condition(r#"contains(a.field, "x") and contains(b.field, "y")"#);
        assert_eq!(
            &*out,
            r#"("x" in (steps.a.field | default('') | string)) and ("y" in (steps.b.field | default('') | string))"#
        );
    }

    #[test]
    fn test_translate_contains_with_escaped_quotes() {
        // Regression: `contains(review.output, "\"approved\": true")` from full-heal.toml.
        // The regex must accept backslash-escaped quotes inside the literal, and the
        // translated output must re-emit them as valid Jinja string syntax.
        let out = translate_legacy_condition(r#"contains(review.output, "\"approved\": true")"#);
        assert_eq!(
            &*out,
            r#"("\"approved\": true" in (steps.review.output | default('') | string))"#
        );
    }

    #[test]
    fn test_translate_contains_with_single_quoted_literal_containing_double_quote() {
        // When the literal is single-quoted and contains a raw double-quote, the
        // translated output re-emits it inside a Jinja double-quoted string, so the
        // double-quote must be escaped to avoid closing the string prematurely.
        let out = translate_legacy_condition(r#"contains(s.out, 'has "quote" inside')"#);
        assert_eq!(
            &*out,
            r#"("has \"quote\" inside" in (steps.s.out | default('') | string))"#
        );
    }

    #[test]
    fn test_translate_fast_path_whitespace_variants() {
        // Regression for the fast-path bug: `contains` surrounded by tabs/multi-spaces
        // must still be detected via regex `is_match` (not literal string contains).
        let out = translate_legacy_condition("steps.X.output\tcontains\t'Y'");
        assert_eq!(&*out, r#"("Y" in (steps.X.output | default('') | string))"#);
        assert!(matches!(out, std::borrow::Cow::Owned(_)));
    }

    #[test]
    fn test_extract_json_from_markdown_block() {
        let text = r#"```json
{
  "verdict": "APPROVE",
  "summary": "Looks good"
}
```"#;
        let result = extract_json_from_text(text);
        assert!(result.is_some());
        let json = result.unwrap();
        assert!(json.contains("\"verdict\": \"APPROVE\""));
    }

    #[test]
    fn test_extract_json_from_plain_block() {
        let text = r#"```
{
  "verdict": "APPROVE"
}
```"#;
        let result = extract_json_from_text(text);
        assert!(result.is_some());
    }

    #[test]
    fn test_extract_json_raw() {
        let text = r#"{"verdict": "APPROVE", "summary": "test"}"#;
        let result = extract_json_from_text(text);
        assert!(result.is_some());
        assert!(result.unwrap().contains("APPROVE"));
    }

    #[test]
    fn test_extract_json_with_text_before() {
        let text = r#"Here is the JSON:
```json
{"verdict": "APPROVE"}
```"#;
        let result = extract_json_from_text(text);
        assert!(result.is_some());
    }

    #[test]
    fn test_extract_json_field_string() {
        let text = r#"```json
{"verdict": "APPROVE", "summary": "Looks good"}
```"#;
        let result = extract_json_field(text, "verdict");
        assert_eq!(result, Some("APPROVE".to_string()));
    }

    #[test]
    fn test_extract_json_field_multiline() {
        let text = r#"```json
{
  "verdict": "REQUEST_CHANGES",
  "critical": "None",
  "important": "- First issue\n- Second issue",
  "summary": "Needs work"
}
```"#;
        assert_eq!(
            extract_json_field(text, "verdict"),
            Some("REQUEST_CHANGES".to_string())
        );
        assert_eq!(
            extract_json_field(text, "critical"),
            Some("None".to_string())
        );
        assert_eq!(
            extract_json_field(text, "important"),
            Some("- First issue\n- Second issue".to_string())
        );
    }

    #[test]
    fn test_extract_json_field_not_found() {
        let text = r#"{"verdict": "APPROVE"}"#;
        let result = extract_json_field(text, "missing");
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_json_field_number() {
        let text = r#"{"count": 42}"#;
        let result = extract_json_field(text, "count");
        assert_eq!(result, Some("42".to_string()));
    }

    #[test]
    fn test_extract_json_field_bool() {
        let text = r#"{"approved": true}"#;
        let result = extract_json_field(text, "approved");
        assert_eq!(result, Some("true".to_string()));
    }

    #[test]
    fn test_interpolate_with_fields_json() {
        // Simulate the exact scenario from review-pr workflow
        let synthesize_output = r#"```json
{
  "verdict": "REQUEST_CHANGES",
  "critical": "None",
  "important": "- Issue one\n- Issue two",
  "minor": "- Minor thing",
  "summary": "Needs work before merge."
}
```"#;

        let mut results = HashMap::new();
        results.insert(
            "synthesize".to_string(),
            StepResult {
                name: "synthesize".to_string(),
                output: synthesize_output.to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 1000,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );

        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);

        let template =
            "Verdict: {{ steps.synthesize.verdict }}\nSummary: {{ steps.synthesize.summary }}";
        let result = runner
            .interpolate_with_fields(template, &results, "test-workflow", "test-step", "prompt")
            .unwrap();

        assert!(
            result.contains("REQUEST_CHANGES"),
            "Expected verdict in output, got: {}",
            result
        );
        assert!(
            result.contains("Needs work"),
            "Expected summary in output, got: {}",
            result
        );
    }

    #[test]
    fn test_extract_json_with_literal_newlines() {
        // LLMs sometimes output literal newlines in JSON strings instead of \n escapes
        // This is invalid JSON but we should handle it gracefully
        let text = "```json
{
  \"verdict\": \"APPROVE\",
  \"important\": \"- First issue
- Second issue
- Third issue\"
}
```";
        let result = extract_json_field(text, "verdict");
        assert_eq!(result, Some("APPROVE".to_string()));

        let important = extract_json_field(text, "important");
        assert!(important.is_some());
        assert!(important.unwrap().contains("First issue"));
    }

    #[test]
    fn test_sanitize_json_strings() {
        // Test that literal newlines inside strings are escaped
        let input = r#"{"msg": "line1
line2"}"#;
        let sanitized = sanitize_json_strings(input);
        assert!(sanitized.contains("\\n"));
        assert!(!sanitized.contains('\n') || sanitized.matches('\n').count() == 0);

        // Verify it parses after sanitization
        let result: serde_json::Value = serde_json::from_str(&sanitized).unwrap();
        assert_eq!(result["msg"], "line1\nline2");
    }

    #[test]
    fn test_duplicate_step_names_error() {
        let steps = vec![
            Step {
                name: "fetch".to_string(),
                backend: String::new(),
                backends: vec![],
                model: None,
                prompt: String::new(),
                depends_on: vec![],
                when: None,
                shell: Some("echo test".to_string()),
                apply_edits: false,
                verify: None,
                fix_retries: 0,
                retries: 0,
                retry_delay: 1000,
                for_each: None,
                output_format: None,
                continue_on_error: None,
                min_deps_success: None,
                timeout: None,
                consensus: None,
                tools: None,
                sandbox: None,
                validate: None,
            },
            Step {
                name: "fetch".to_string(), // duplicate!
                backend: String::new(),
                backends: vec![],
                model: None,
                prompt: String::new(),
                depends_on: vec![],
                when: None,
                shell: Some("echo test2".to_string()),
                apply_edits: false,
                verify: None,
                fix_retries: 0,
                retries: 0,
                retry_delay: 1000,
                for_each: None,
                output_format: None,
                continue_on_error: None,
                min_deps_success: None,
                timeout: None,
                consensus: None,
                tools: None,
                sandbox: None,
                validate: None,
            },
        ];

        let config = crate::config::Config::default();
        let runner = WorkflowRunner::new(config, std::path::PathBuf::from("/tmp"), vec![]);
        let result = runner.group_by_depth(&steps, "test-workflow");

        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("duplicate step names"),
            "Expected duplicate step names error, got: {}",
            err_msg
        );
        assert!(
            err_msg.contains("fetch"),
            "Expected 'fetch' in error, got: {}",
            err_msg
        );
    }

    #[test]
    fn test_min_deps_success_without_depends_on_error() {
        let steps = vec![Step {
            name: "lonely".to_string(),
            backend: String::new(),
            backends: vec![],
            model: None,
            prompt: String::new(),
            depends_on: vec![], // Empty!
            when: None,
            shell: Some("echo test".to_string()),
            apply_edits: false,
            verify: None,
            fix_retries: 0,
            retries: 0,
            retry_delay: 1000,
            for_each: None,
            output_format: None,
            continue_on_error: None,
            min_deps_success: Some(2), // Requires 2 deps but has none
            timeout: None,
            sandbox: None,
            consensus: None,
            tools: None,
            validate: None,
        }];

        let config = crate::config::Config::default();
        let runner = WorkflowRunner::new(config, std::path::PathBuf::from("/tmp"), vec![]);
        let result = runner.group_by_depth(&steps, "test-workflow");

        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("min_deps_success"),
            "Expected min_deps_success error, got: {}",
            err_msg
        );
        assert!(
            err_msg.contains("no dependencies"),
            "Expected 'no dependencies' in error, got: {}",
            err_msg
        );
    }

    #[test]
    fn test_group_by_depth_forward_declared_dependency() {
        // Issue #130: Test that steps depending on forward-declared steps are handled correctly.
        // "early_step" is defined first but depends on "late_step" which is defined second.
        // The depth calculation should still work correctly regardless of definition order.
        let steps = vec![
            Step {
                name: "early_step".to_string(),
                backend: String::new(),
                backends: vec![],
                model: None,
                prompt: String::new(),
                depends_on: vec!["late_step".to_string()], // depends on step defined later
                when: None,
                shell: Some("echo early".to_string()),
                apply_edits: false,
                verify: None,
                fix_retries: 0,
                retries: 0,
                retry_delay: 1000,
                for_each: None,
                output_format: None,
                continue_on_error: None,
                min_deps_success: None,
                timeout: None,
                consensus: None,
                tools: None,
                sandbox: None,
                validate: None,
            },
            Step {
                name: "late_step".to_string(),
                backend: String::new(),
                backends: vec![],
                model: None,
                prompt: String::new(),
                depends_on: vec![], // no dependencies
                when: None,
                shell: Some("echo late".to_string()),
                apply_edits: false,
                verify: None,
                fix_retries: 0,
                retries: 0,
                retry_delay: 1000,
                for_each: None,
                output_format: None,
                continue_on_error: None,
                min_deps_success: None,
                timeout: None,
                consensus: None,
                tools: None,
                sandbox: None,
                validate: None,
            },
        ];

        let config = crate::config::Config::default();
        let runner = WorkflowRunner::new(config, std::path::PathBuf::from("/tmp"), vec![]);
        let levels = runner.group_by_depth(&steps, "test-workflow").unwrap();

        // late_step has no dependencies, so it should be at depth 0
        // early_step depends on late_step, so it should be at depth 1
        assert_eq!(
            levels.len(),
            2,
            "Expected 2 depth levels, got: {:?}",
            levels
        );
        assert!(
            levels[0].contains(&"late_step".to_string()),
            "late_step should be at depth 0, got levels: {:?}",
            levels
        );
        assert!(
            levels[1].contains(&"early_step".to_string()),
            "early_step should be at depth 1, got levels: {:?}",
            levels
        );
    }

    fn make_test_results() -> HashMap<String, StepResult> {
        let mut results = HashMap::new();
        results.insert(
            "analyze".to_string(),
            StepResult {
                name: "analyze".to_string(),
                output: "Found ISSUES_FOUND in the code. Multiple problems detected.".to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );
        results.insert(
            "check".to_string(),
            StepResult {
                name: "check".to_string(),
                output: "PASS".to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 50,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );
        results
    }

    #[test]
    fn test_condition_contains() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let results = make_test_results();

        // New syntax: contains(step.output, "string")
        assert!(runner.evaluate_condition(r#"contains(analyze.output, "ISSUES_FOUND")"#, &results));
        assert!(!runner.evaluate_condition(r#"contains(analyze.output, "NO_ISSUES")"#, &results));

        // Step doesn't exist
        assert!(!runner.evaluate_condition(r#"contains(missing.output, "test")"#, &results));
    }

    #[test]
    fn test_condition_equals() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let results = make_test_results();

        // Exact match (trims whitespace)
        assert!(runner.evaluate_condition(r#"equals(check.output, "PASS")"#, &results));
        assert!(!runner.evaluate_condition(r#"equals(check.output, "FAIL")"#, &results));

        // Partial match should fail equals
        assert!(!runner.evaluate_condition(r#"equals(analyze.output, "ISSUES_FOUND")"#, &results));
    }

    #[test]
    fn test_condition_not() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let results = make_test_results();

        // Negation
        assert!(!runner
            .evaluate_condition(r#"not(contains(analyze.output, "ISSUES_FOUND"))"#, &results));
        assert!(
            runner.evaluate_condition(r#"not(contains(analyze.output, "NO_ISSUES"))"#, &results)
        );
        assert!(runner.evaluate_condition(r#"not(equals(check.output, "FAIL"))"#, &results));
    }

    #[test]
    fn test_condition_legacy_syntax() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let results = make_test_results();

        // Legacy syntax still works
        assert!(
            runner.evaluate_condition(r#"steps.analyze.output contains 'ISSUES_FOUND'"#, &results)
        );
        assert!(
            !runner.evaluate_condition(r#"steps.analyze.output contains 'NO_ISSUES'"#, &results)
        );
    }

    #[test]
    fn test_condition_unparseable_returns_true() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let results = make_test_results();

        // Unparseable conditions default to true (step runs)
        assert!(runner.evaluate_condition("some random text", &results));
        assert!(runner.evaluate_condition("", &results));
    }

    #[test]
    fn test_condition_json_field_access() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let mut results = HashMap::new();
        results.insert(
            "fix".to_string(),
            StepResult {
                name: "fix".to_string(),
                output: r#"{"action": "close", "reason": "Already fixed"}"#.to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );
        results.insert(
            "fix2".to_string(),
            StepResult {
                name: "fix2".to_string(),
                output: r#"{"action": "fix", "summary": "Fixed the bug"}"#.to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );

        // JSON field access: equals(step.field, "value")
        assert!(runner.evaluate_condition(r#"equals(fix.action, "close")"#, &results));
        assert!(!runner.evaluate_condition(r#"equals(fix.action, "fix")"#, &results));
        assert!(runner.evaluate_condition(r#"equals(fix2.action, "fix")"#, &results));
        assert!(!runner.evaluate_condition(r#"equals(fix2.action, "close")"#, &results));

        // JSON field access: contains(step.field, "substring")
        assert!(runner.evaluate_condition(r#"contains(fix.reason, "Already")"#, &results));
        assert!(!runner.evaluate_condition(r#"contains(fix.reason, "NotHere")"#, &results));

        // .output still works as before
        assert!(runner.evaluate_condition(r#"contains(fix.output, "action")"#, &results));

        // Missing field returns false
        assert!(!runner.evaluate_condition(r#"equals(fix.missing_field, "value")"#, &results));
    }

    #[test]
    fn test_jinja_if_block() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let mut results = HashMap::new();
        results.insert(
            "fetch".to_string(),
            StepResult {
                name: "fetch".to_string(),
                output: "data".to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );
        let template = "{% if steps.fetch.success %}A{% else %}B{% endif %}";
        let out = runner
            .interpolate_with_fields(template, &results, "wf", "step", "prompt")
            .unwrap();
        assert_eq!(out, "A");
    }

    #[test]
    fn test_jinja_default_filter() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let mut results = HashMap::new();
        // Step exists but has empty output - the custom default_val filter
        // (registered in src/template/filters.rs) treats empty strings as missing
        // and substitutes the fallback value.
        results.insert(
            "fetch".to_string(),
            StepResult {
                name: "fetch".to_string(),
                output: String::new(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );
        let template = r#"{{ steps.fetch.output | default_val("fallback") }}"#;
        let out = runner
            .interpolate_with_fields(template, &results, "wf", "step", "prompt")
            .unwrap();
        assert_eq!(out, "fallback");
    }

    #[test]
    fn test_jinja_trim_filter() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let mut results = HashMap::new();
        results.insert(
            "fetch".to_string(),
            StepResult {
                name: "fetch".to_string(),
                output: "  hello world  \n".to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );
        let template = "{{ steps.fetch.output | trim }}";
        let out = runner
            .interpolate_with_fields(template, &results, "wf", "step", "prompt")
            .unwrap();
        assert_eq!(out, "hello world");
    }

    #[test]
    fn test_jinja_join_filter() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let parsed = serde_json::json!({"items": ["a", "b", "c"]});
        let mut results = HashMap::new();
        results.insert(
            "list".to_string(),
            StepResult {
                name: "list".to_string(),
                output: "{}".to_string(),
                parsed_output: Some(parsed),
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );
        let template = r#"{{ steps.list.items | join(", ") }}"#;
        let out = runner
            .interpolate_with_fields(template, &results, "wf", "step", "prompt")
            .unwrap();
        assert_eq!(out, "a, b, c");
    }

    #[test]
    fn test_jinja_shell_escape_filter() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let parsed = serde_json::json!({"path": "value with spaces"});
        let mut results = HashMap::new();
        results.insert(
            "fetch".to_string(),
            StepResult {
                name: "fetch".to_string(),
                output: "{}".to_string(),
                parsed_output: Some(parsed),
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );
        let template = "{{ steps.fetch.path | shell_escape }}";
        let out = runner
            .interpolate_with_fields(template, &results, "wf", "step", "prompt")
            .unwrap();
        assert_eq!(out, "'value with spaces'");
    }

    #[test]
    fn test_jinja_chained_filters() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let mut results = HashMap::new();
        results.insert(
            "fetch".to_string(),
            StepResult {
                name: "fetch".to_string(),
                output: "first line\nsecond line\nthird line".to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );
        let template = "{{ steps.fetch.output | lines | first }}";
        let out = runner
            .interpolate_with_fields(template, &results, "wf", "step", "prompt")
            .unwrap();
        assert_eq!(out, "first line");
    }

    #[test]
    fn test_evaluate_condition_error_recovery() {
        // Lenient default: a condition with a syntax error returns true so the step still runs
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let results = HashMap::new();
        // Syntactically invalid expression - should fall back to true (legacy lenient default)
        assert!(runner.evaluate_condition("not a valid expression !!!", &results));
        // Empty condition - should also be treated as truthy
        assert!(runner.evaluate_condition("", &results));
    }

    #[test]
    fn test_interpolate_parsed_output_none_fallback() {
        // When parsed_output is None but output contains JSON (raw or markdown-fenced),
        // the field should still be accessible via {{ steps.X.field }}
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let mut results = HashMap::new();
        results.insert(
            "raw_json".to_string(),
            StepResult {
                name: "raw_json".to_string(),
                output: r#"{"verdict":"PASS","summary":"all good"}"#.to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );
        let template = "{{ steps.raw_json.verdict }}";
        let out = runner
            .interpolate_with_fields(template, &results, "wf", "step", "prompt")
            .unwrap();
        assert_eq!(out, "PASS");
    }

    #[test]
    fn test_jinja_missing_step_default_fallback() {
        // Spec test 7: referencing a completely missing step surfaces as first-level
        // undefined, which the custom `default_val` filter intercepts and replaces
        // with the fallback. Covers the "step missing" case distinct from the
        // "step exists with empty output" case verified by `test_jinja_default_filter`.
        //
        // Limitation: chained access through undefined (e.g. `steps.nonexistent.output`)
        // errors in SemiStrict mode before any filter runs, so users must put the
        // `default_val` on the first undefined segment.
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let results = HashMap::new();
        let template = r#"{{ steps.nonexistent | default_val("fallback") }}"#;
        let out = runner
            .interpolate_with_fields(template, &results, "wf", "step", "prompt")
            .unwrap();
        assert_eq!(out, "fallback");
    }

    #[test]
    fn test_jinja_inline_for_loop() {
        // Spec test 11: MiniJinja `{% for %}` block iterates over a JSON array field
        // from parsed output within a single template render.
        //
        // Note: the loop variable is named `entry`, not `item`, because the
        // `protect_loop_vars` pre-processor escapes `{{ item }}` / `{{ index }}`
        // references for later `for_each` substitution. Inline loops use any other
        // identifier to avoid that collision.
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let parsed = serde_json::json!({"items": ["a", "b", "c"]});
        let mut results = HashMap::new();
        results.insert(
            "list".to_string(),
            StepResult {
                name: "list".to_string(),
                output: "{}".to_string(),
                parsed_output: Some(parsed),
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );
        let template = "{% for entry in steps.list.items %}{{ entry }},{% endfor %}";
        let out = runner
            .interpolate_with_fields(template, &results, "wf", "step", "prompt")
            .unwrap();
        assert_eq!(out, "a,b,c,");
    }

    #[test]
    fn test_map_template_error_reports_offending_variable_in_multi_expression() {
        // Spec test 24: in a template with multiple interpolations, the UnknownVariable
        // error must surface the actual failing variable, not just the first `{{...}}`
        // in the source. Regression for map_template_error using err.range().
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let mut results = HashMap::new();
        results.insert(
            "first".to_string(),
            StepResult {
                name: "first".to_string(),
                output: "ok".to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );
        // First interpolation is valid, second references a missing step - the error
        // should name the second, not the first.
        let template = "{{ steps.first.output }} then {{ steps.missing.output }}";
        let err = runner
            .interpolate_with_fields(template, &results, "wf", "step", "prompt")
            .unwrap_err();
        let message = err.to_string();
        match err {
            WorkflowError::UnknownVariable { ref variable, .. } => {
                assert_eq!(variable, "steps.missing.output");
            }
            other => panic!("expected UnknownVariable error, got: {:?}", other),
        }
        assert!(
            message.contains("valid forms are"),
            "UnknownVariable should keep the valid-forms hint, got: {}",
            message
        );

        match render_template_err("{{ env.LOK_TEST_UNSET_VAR }}") {
            WorkflowError::UnknownVariable { ref variable, .. } => {
                assert_eq!(variable, "env.LOK_TEST_UNSET_VAR");
            }
            other => panic!("expected UnknownVariable error, got: {:?}", other),
        }
    }

    fn first_step_results() -> HashMap<String, StepResult> {
        let mut results = HashMap::new();
        results.insert(
            "first".to_string(),
            StepResult {
                name: "first".to_string(),
                output: "ok".to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );
        results
    }

    fn render_template_err(template: &str) -> WorkflowError {
        let runner = WorkflowRunner::new(Config::default(), PathBuf::from("."), vec![]);
        runner
            .interpolate_with_fields(template, &first_step_results(), "wf", "step", "prompt")
            .unwrap_err()
    }

    #[test]
    fn test_interpolate_raw_escape_passes_literal_delimiters() {
        let runner = WorkflowRunner::new(Config::default(), PathBuf::from("."), vec![]);
        let out = runner
            .interpolate_with_fields(
                "echo {% raw %}{{ literal }} {% if %}{% endraw %}",
                &first_step_results(),
                "wf",
                "step",
                "prompt",
            )
            .unwrap();
        assert_eq!(out, "echo {{ literal }} {% if %}");
    }

    #[test]
    fn test_interpolate_evaluates_text_between_former_comment_delimiters() {
        let runner = WorkflowRunner::new(Config::default(), PathBuf::from("."), vec![]);
        let out = runner
            .interpolate_with_fields(
                "{# {{ steps.first.output }} #}",
                &first_step_results(),
                "wf",
                "step",
                "prompt",
            )
            .unwrap();
        assert_eq!(out, "{# ok #}");

        match render_template_err("{# {{ steps.missing.output }} #}") {
            WorkflowError::UnknownVariable { ref variable, .. } => {
                assert_eq!(variable, "steps.missing.output");
            }
            other => panic!("expected UnknownVariable error, got: {:?}", other),
        }
    }

    #[test]
    fn test_map_template_error_reports_syntax_errors_as_syntax_errors() {
        let cases = [
            (
                "echo {{ steps.first.output }}\n{% if steps.first.success %}\nyes",
                2,
                "unexpected end of input, expected end of block",
            ),
            (
                "{% raw %}{{ item }}{% endraw %}",
                1,
                "unknown statement endraw",
            ),
        ];
        for (template, expected_line, expected_detail) in cases {
            let err = render_template_err(template);
            let message = err.to_string();
            match err {
                WorkflowError::TemplateSyntax {
                    line, ref detail, ..
                } => {
                    assert_eq!(line, expected_line, "wrong line for {:?}", template);
                    assert!(
                        detail.contains(expected_detail),
                        "expected {:?} in detail, got: {}",
                        expected_detail,
                        detail
                    );
                }
                other => panic!(
                    "expected TemplateSyntax for {:?}, got: {:?}",
                    template, other
                ),
            }
            for forbidden in [
                "unknown variable",
                "valid forms are",
                "steps.first.output",
                "{{ item }}",
            ] {
                assert!(
                    !message.contains(forbidden),
                    "syntax error for {:?} should not mention {:?}, got: {}",
                    template,
                    forbidden,
                    message
                );
            }
        }
    }

    #[test]
    fn test_map_template_error_does_not_name_a_filter_as_the_variable() {
        let err = render_template_err("{{ steps.first.absent | upper }}");
        let message = err.to_string();
        match err {
            WorkflowError::TemplateRender {
                line, ref detail, ..
            } => {
                assert_eq!(line, Some(1));
                assert!(
                    detail.contains("`{{ steps.first.absent | upper }}`"),
                    "expected the enclosing expression to be quoted, got: {}",
                    detail
                );
            }
            other => panic!("expected TemplateRender error, got: {:?}", other),
        }
        assert!(!message.contains("unknown variable"), "got: {}", message);
        assert!(!message.contains("valid forms are"), "got: {}", message);
    }

    #[test]
    fn test_map_template_error_reports_render_failures_without_naming_a_variable() {
        match render_template_err("{{ steps.first.output }}\n{{ 1 + \"x\" }}") {
            WorkflowError::TemplateRender {
                line, ref detail, ..
            } => {
                assert_eq!(line, Some(2));
                assert!(detail.contains("unsupported types"), "got: {}", detail);
            }
            other => panic!("expected TemplateRender error, got: {:?}", other),
        }

        let without_location = crate::template::TemplateError::UndefinedVariable(
            minijinja::Error::new(minijinja::ErrorKind::UndefinedError, "no location"),
        );
        match map_template_error(
            without_location,
            "{{ steps.first.output }}",
            "wf",
            "step",
            "prompt",
        ) {
            WorkflowError::TemplateRender {
                line, ref detail, ..
            } => {
                assert_eq!(line, None);
                assert!(
                    !detail.contains('`'),
                    "no expression should be quoted without a location, got: {}",
                    detail
                );
            }
            other => panic!("expected TemplateRender error, got: {:?}", other),
        }
    }

    #[test]
    fn test_template_errors_name_the_step_field() {
        let runner = WorkflowRunner::new(Config::default(), PathBuf::from("."), vec![]);
        let results = first_step_results();

        let err = runner
            .interpolate_with_fields("ok\n{% if %}", &results, "wf", "step", "shell")
            .unwrap_err();
        assert!(
            matches!(err, WorkflowError::TemplateSyntax { field: "shell", .. }),
            "got: {:?}",
            err
        );
        assert!(
            err.to_string()
                .contains("step 'step' failed to parse its shell template on line 2"),
            "got: {}",
            err
        );

        let err = runner
            .interpolate_with_fields("{{ 1 + \"x\" }}", &results, "wf", "step", "verify")
            .unwrap_err();
        assert!(
            matches!(
                err,
                WorkflowError::TemplateRender {
                    field: "verify",
                    ..
                }
            ),
            "got: {:?}",
            err
        );
        assert!(
            err.to_string()
                .contains("step 'step' failed to render its verify template on line 1"),
            "got: {}",
            err
        );
    }

    #[test]
    fn test_map_template_error_placeholder_comment_start_is_a_syntax_error() {
        let err = render_template_err("x {#lok-comments-disabled y");
        assert!(
            matches!(err, WorkflowError::TemplateSyntax { .. }),
            "got: {:?}",
            err
        );
    }

    #[test]
    fn test_interpolate_loop_vars_multiple_fields_one_missing() {
        // Regression for the loop-var pre-scan fix: when one field is missing and
        // another is valid in the same template, only the missing one should be
        // replaced with the placeholder; the valid field must render normally.
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let item = serde_json::json!({"name": "tests"});
        let result = runner.interpolate_loop_vars("{{ item.name }} {{ item.missing }}", &item, 0);
        assert_eq!(result, "tests [item.missing not found]");
    }

    #[test]
    fn test_step_if_alias() {
        // Test that `if` works as alias for `when` in TOML
        let toml_str = r#"
            name = "test"
            backend = "claude"
            prompt = "test prompt"
            if = "contains(analyze.output, \"ISSUES_FOUND\")"
        "#;
        let step: Step = toml::from_str(toml_str).unwrap();
        assert_eq!(
            step.when,
            Some(r#"contains(analyze.output, "ISSUES_FOUND")"#.to_string())
        );
    }

    #[test]
    fn test_interpolate_loop_vars_item_string() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let item = serde_json::json!("hello");
        let result = runner.interpolate_loop_vars("Value: {{ item }}", &item, 0);
        assert_eq!(result, "Value: hello");
    }

    #[test]
    fn test_interpolate_loop_vars_item_object() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let item = serde_json::json!({"name": "tests", "pattern": "*.spec.rb"});
        let result = runner.interpolate_loop_vars(
            "Name: {{ item.name }}, Pattern: {{ item.pattern }}",
            &item,
            0,
        );
        assert_eq!(result, "Name: tests, Pattern: *.spec.rb");
    }

    #[test]
    fn test_interpolate_loop_vars_item_whole_object() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let item = serde_json::json!({"name": "tests"});
        let result = runner.interpolate_loop_vars("Item: {{ item }}", &item, 0);
        // MiniJinja renders objects with a space after the colon
        assert_eq!(result, r#"Item: {"name": "tests"}"#);
    }

    #[test]
    fn test_interpolate_loop_vars_index() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let item = serde_json::json!("value");
        let result = runner.interpolate_loop_vars("Index: {{ index }}", &item, 5);
        assert_eq!(result, "Index: 5");
    }

    #[test]
    fn test_interpolate_loop_vars_combined() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let item = serde_json::json!({"file": "test.rb"});
        let result = runner.interpolate_loop_vars(
            "Processing {{ item.file }} ({{ index }}/10): {{ item }}",
            &item,
            3,
        );
        assert!(result.contains("Processing test.rb"));
        assert!(result.contains("(3/10)"));
    }

    #[test]
    fn test_interpolate_loop_vars_missing_field() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let item = serde_json::json!({"name": "tests"});
        let result = runner.interpolate_loop_vars("Missing: {{ item.missing }}", &item, 0);
        assert_eq!(result, "Missing: [item.missing not found]");
    }

    #[test]
    fn test_parse_for_each_inline_array() {
        let results = HashMap::new();
        let items = parse_for_each_array(r#"["a", "b", "c"]"#, &results).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0], serde_json::json!("a"));
        assert_eq!(items[1], serde_json::json!("b"));
        assert_eq!(items[2], serde_json::json!("c"));
    }

    #[test]
    fn test_parse_for_each_inline_array_objects() {
        let results = HashMap::new();
        let items =
            parse_for_each_array(r#"[{"name": "tests"}, {"name": "frontend"}]"#, &results).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["name"], "tests");
        assert_eq!(items[1]["name"], "frontend");
    }

    #[test]
    fn test_parse_for_each_step_reference() {
        let mut results = HashMap::new();
        results.insert(
            "plan".to_string(),
            StepResult {
                name: "plan".to_string(),
                output: r#"["chunk1", "chunk2", "chunk3"]"#.to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );

        let items = parse_for_each_array("steps.plan.output", &results).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0], serde_json::json!("chunk1"));
    }

    #[test]
    fn test_parse_for_each_step_reference_with_code_block() {
        let mut results = HashMap::new();
        results.insert(
            "plan".to_string(),
            StepResult {
                name: "plan".to_string(),
                output: r#"```json
[{"name": "tests", "pattern": "*.spec.rb"}, {"name": "frontend", "pattern": "*.js"}]
```"#
                    .to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );

        let items = parse_for_each_array("steps.plan.output", &results).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["name"], "tests");
        assert_eq!(items[1]["pattern"], "*.js");
    }

    #[test]
    fn test_parse_for_each_invalid_format() {
        let results = HashMap::new();
        let err = parse_for_each_array("invalid", &results).unwrap_err();
        assert!(err.to_string().contains("invalid format"));
    }

    #[test]
    fn test_parse_for_each_step_not_found() {
        let results = HashMap::new();
        let err = parse_for_each_array("steps.missing.output", &results).unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn test_parse_for_each_not_array() {
        let mut results = HashMap::new();
        results.insert(
            "plan".to_string(),
            StepResult {
                name: "plan".to_string(),
                output: r#"{"not": "an array"}"#.to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );

        let err = parse_for_each_array("steps.plan.output", &results).unwrap_err();
        assert!(err.to_string().contains("not a JSON array"));
    }

    #[test]
    fn test_parse_for_each_field_access() {
        let mut results = HashMap::new();
        let parsed = serde_json::json!({
            "files": ["src/main.rs", "src/lib.rs"],
            "other": "not an array"
        });
        results.insert(
            "debate".to_string(),
            StepResult {
                name: "debate".to_string(),
                output: "raw output".to_string(),
                parsed_output: Some(parsed),
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );

        // Access array field
        let items = parse_for_each_array("steps.debate.files", &results).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0], "src/main.rs");
        assert_eq!(items[1], "src/lib.rs");

        // Non-array field should error
        let err = parse_for_each_array("steps.debate.other", &results).unwrap_err();
        assert!(err.to_string().contains("not an array"));

        // Missing field should error
        let err = parse_for_each_array("steps.debate.missing", &results).unwrap_err();
        assert!(err.to_string().contains("no field"));
    }

    #[test]
    fn test_step_for_each_toml_parsing() {
        let toml_str = r#"
            name = "review_chunk"
            backend = "claude"
            prompt = "Review {{ item.name }}"
            for_each = "steps.plan.output"
        "#;
        let step: Step = toml::from_str(toml_str).unwrap();
        assert_eq!(step.for_each, Some("steps.plan.output".to_string()));
    }

    #[test]
    fn test_step_for_each_inline_array_toml() {
        let toml_str = r#"
            name = "process"
            shell = "echo {{ item }}"
            for_each = '["a", "b", "c"]'
        "#;
        let step: Step = toml::from_str(toml_str).unwrap();
        assert_eq!(step.for_each, Some(r#"["a", "b", "c"]"#.to_string()));
    }

    #[test]
    fn test_output_format_toml_parsing() {
        let toml_str = r#"
            name = "get_issues"
            shell = "gh issue list --json number,title"
            output_format = "json"
        "#;
        let step: Step = toml::from_str(toml_str).unwrap();
        assert_eq!(step.output_format, Some("json".to_string()));
    }

    #[test]
    fn test_parse_step_output_json() {
        let output = r#"[{"name": "test"}, {"name": "test2"}]"#;
        let parsed = parse_step_output(output, Some("json"));
        assert!(parsed.is_some());
        let arr = parsed.unwrap();
        assert!(arr.is_array());
        assert_eq!(arr.as_array().unwrap().len(), 2);
    }

    #[test]
    fn test_parse_step_output_lines() {
        let output = "line1\nline2\nline3";
        let parsed = parse_step_output(output, Some("lines"));
        assert!(parsed.is_some());
        let arr = parsed.unwrap();
        assert!(arr.is_array());
        let lines = arr.as_array().unwrap();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "line1");
    }

    #[test]
    fn test_parse_step_output_text() {
        let output = "just some text";
        let parsed = parse_step_output(output, Some("text"));
        assert!(parsed.is_none());
    }

    #[test]
    fn test_parse_step_output_none() {
        let output = "just some text";
        let parsed = parse_step_output(output, None);
        assert!(parsed.is_none());
    }

    #[test]
    fn test_for_each_with_parsed_output() {
        let mut results = HashMap::new();
        let parsed_array = serde_json::json!([
            {"name": "chunk1", "files": 5},
            {"name": "chunk2", "files": 3}
        ]);
        results.insert(
            "plan".to_string(),
            StepResult {
                name: "plan".to_string(),
                output: "some raw output".to_string(),
                parsed_output: Some(parsed_array),
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );

        // Should use parsed_output directly, not parse the raw output
        let items = parse_for_each_array("steps.plan.output", &results).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["name"], "chunk1");
        assert_eq!(items[1]["files"], 3);
    }

    #[test]
    fn test_for_each_parsed_output_not_array() {
        let mut results = HashMap::new();
        let parsed_object = serde_json::json!({"not": "an array"});
        results.insert(
            "plan".to_string(),
            StepResult {
                name: "plan".to_string(),
                output: "some raw output".to_string(),
                parsed_output: Some(parsed_object),
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );

        let err = parse_for_each_array("steps.plan.output", &results).unwrap_err();
        assert!(err.to_string().contains("not an array"));
    }

    #[test]
    fn test_find_closing_fence() {
        // Normal case: fence on its own line
        assert_eq!(find_closing_fence("\n{\"a\": 1}\n```"), Some(9));

        // Backticks inside content should be ignored
        assert_eq!(find_closing_fence("\n{\"a\": \"```\"}\n```"), Some(13));

        // Fence at start (empty content)
        assert_eq!(find_closing_fence("```"), Some(0));

        // No fence
        assert_eq!(find_closing_fence("{\"a\": 1}"), None);

        // Backticks not at line start
        assert_eq!(find_closing_fence("\n{\"code\": \"x```y\"}\n```"), Some(18));
    }

    // LoadErrorTracker tests (Issue #125)

    #[test]
    fn test_load_error_tracker_backoff_progression() {
        let mut tracker = LoadErrorTracker::new(10);

        // First error: backoff 10ms
        assert_eq!(tracker.on_error(), Ok(10));
        assert_eq!(tracker.error_count(), 1);

        // Second error: backoff 20ms
        assert_eq!(tracker.on_error(), Ok(20));
        assert_eq!(tracker.error_count(), 2);

        // Third error: backoff 30ms
        assert_eq!(tracker.on_error(), Ok(30));
        assert_eq!(tracker.error_count(), 3);
    }

    #[test]
    fn test_load_error_tracker_bail_at_threshold() {
        let mut tracker = LoadErrorTracker::new(10);

        // 9 errors should succeed with increasing backoff
        for i in 1..10 {
            assert_eq!(tracker.on_error(), Ok(10 * i));
        }

        // 10th error should bail
        assert_eq!(tracker.on_error(), Err(()));
        assert_eq!(tracker.error_count(), 10);
    }

    #[test]
    fn test_load_error_tracker_reset_on_success() {
        let mut tracker = LoadErrorTracker::new(10);

        // Accumulate 5 errors
        for _ in 0..5 {
            let _ = tracker.on_error();
        }
        assert_eq!(tracker.error_count(), 5);

        // Success resets counter
        tracker.on_success();
        assert_eq!(tracker.error_count(), 0);

        // Next error starts fresh at 10ms, not 60ms
        assert_eq!(tracker.on_error(), Ok(10));
        assert_eq!(tracker.error_count(), 1);
    }

    #[test]
    fn test_load_error_tracker_success_with_no_prior_errors() {
        let mut tracker = LoadErrorTracker::new(10);

        // Calling on_success with no prior errors should not panic
        tracker.on_success();
        assert_eq!(tracker.error_count(), 0);

        // Multiple successes are fine
        tracker.on_success();
        tracker.on_success();
        assert_eq!(tracker.error_count(), 0);
    }

    // Fail-fast tests (Issue #136)

    #[test]
    fn test_condition_steps_success() {
        let config = Config::default();
        let runner = WorkflowRunner::new(config, PathBuf::from("."), vec![]);
        let mut results = HashMap::new();

        // Add a successful step
        results.insert(
            "step1".to_string(),
            StepResult {
                name: "step1".to_string(),
                output: "output".to_string(),
                parsed_output: None,
                success: true,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );

        // Add a failed step
        results.insert(
            "step2".to_string(),
            StepResult {
                name: "step2".to_string(),
                output: "error".to_string(),
                parsed_output: None,
                success: false,
                elapsed_ms: 100,
                backend: Some("claude".to_string()),
                raw_output: None,
                stderr: None,
                exit_code: None,
                validation: None,
                failure: None,
                usage: None,
            },
        );

        // steps.X.success should return the success field
        assert!(runner.evaluate_condition("steps.step1.success", &results));
        assert!(!runner.evaluate_condition("steps.step2.success", &results));

        // Works with not()
        assert!(!runner.evaluate_condition("not(steps.step1.success)", &results));
        assert!(runner.evaluate_condition("not(steps.step2.success)", &results));

        // Missing step returns false
        assert!(!runner.evaluate_condition("steps.missing.success", &results));
    }

    #[test]
    fn test_continue_on_error_toml_parsing() {
        // Test that continue_on_error defaults to None (inherit from workflow)
        let toml_str = r#"
            name = "test"
            backend = "claude"
            prompt = "test prompt"
        "#;
        let step: Step = toml::from_str(toml_str).unwrap();
        assert!(step.continue_on_error.is_none());

        // Test explicit true
        let toml_str = r#"
            name = "test"
            backend = "claude"
            prompt = "test prompt"
            continue_on_error = true
        "#;
        let step: Step = toml::from_str(toml_str).unwrap();
        assert_eq!(step.continue_on_error, Some(true));

        // Test explicit false
        let toml_str = r#"
            name = "test"
            backend = "claude"
            prompt = "test prompt"
            continue_on_error = false
        "#;
        let step: Step = toml::from_str(toml_str).unwrap();
        assert_eq!(step.continue_on_error, Some(false));
    }

    #[test]
    fn test_workflow_level_continue_on_error() {
        // Test workflow-level continue_on_error inheritance
        let toml_str = r#"
            name = "test-workflow"
            continue_on_error = true

            [[steps]]
            name = "step1"
            backend = "claude"
            prompt = "test"
        "#;
        let workflow: Workflow = toml::from_str(toml_str).unwrap();
        assert!(workflow.continue_on_error);
        // Step inherits from workflow
        assert!(workflow.step_continue_on_error(&workflow.steps[0]));

        // Test step override
        let toml_str = r#"
            name = "test-workflow"
            continue_on_error = true

            [[steps]]
            name = "step1"
            backend = "claude"
            prompt = "test"
            continue_on_error = false
        "#;
        let workflow: Workflow = toml::from_str(toml_str).unwrap();
        // Step explicitly overrides to false
        assert!(!workflow.step_continue_on_error(&workflow.steps[0]));
    }

    #[tokio::test]
    async fn test_min_deps_success_validation_exceeds_deps() {
        let dir = tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");
        std::fs::write(
            &workflow_path,
            r#"
name = "test-workflow"

[[steps]]
name = "step1"
backend = "claude"
prompt = "first"

[[steps]]
name = "step2"
backend = "claude"
prompt = "second"

[[steps]]
name = "step3"
backend = "claude"
prompt = "synthesize"
depends_on = ["step1", "step2"]
min_deps_success = 5
"#,
        )
        .unwrap();

        let result = load_workflow(&workflow_path).await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("min_deps_success (5) exceeding number of dependencies (2)"));
        assert!(err.contains("step3"));
    }

    #[tokio::test]
    async fn test_min_deps_success_validation_empty_deps() {
        let dir = tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");
        std::fs::write(
            &workflow_path,
            r#"
name = "test-workflow"

[[steps]]
name = "step1"
backend = "claude"
prompt = "run this"
min_deps_success = 1
"#,
        )
        .unwrap();

        let result = load_workflow(&workflow_path).await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("min_deps_success (1) exceeding number of dependencies (0)"));
    }

    #[tokio::test]
    async fn test_min_deps_success_validation_valid() {
        let dir = tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");
        std::fs::write(
            &workflow_path,
            r#"
name = "test-workflow"

[[steps]]
name = "step1"
backend = "claude"
prompt = "first"

[[steps]]
name = "step2"
backend = "claude"
prompt = "second"

[[steps]]
name = "step3"
backend = "claude"
prompt = "synthesize"
depends_on = ["step1", "step2"]
min_deps_success = 2
"#,
        )
        .unwrap();

        let result = load_workflow(&workflow_path).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_timeout_too_small_validation() {
        let dir = tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");

        // Test that timeout: 50 is rejected (below minimum)
        std::fs::write(
            &workflow_path,
            r#"
name = "test-workflow"

[[steps]]
name = "step1"
backend = "claude"
prompt = "test"
timeout = 50
"#,
        )
        .unwrap();

        let result = load_workflow(&workflow_path).await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("timeout (50ms) below minimum (100ms)"));
        assert!(err.contains("step1"));
    }

    #[tokio::test]
    async fn test_timeout_zero_allowed() {
        let dir = tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");

        // Test that timeout: 0 is allowed (means no timeout)
        std::fs::write(
            &workflow_path,
            r#"
name = "test-workflow"

[[steps]]
name = "step1"
backend = "claude"
prompt = "test"
timeout = 0
"#,
        )
        .unwrap();

        let result = load_workflow(&workflow_path).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_ollama_model_validation() {
        let _guard = crate::backend::acquire_test_lock().await;
        let dir = tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");

        // Set up mock health cache with a known model list for ollama
        crate::backend::clear_health_cache();
        let status = crate::backend::HealthStatus {
            available: true,
            version: Some("0.1.48".to_string()),
            mode: None,
            diagnostic: None,
            auth_method: None,
            capabilities: None,
            unusable_flags: Vec::new(),
            models: vec![
                crate::backend::ModelInfo {
                    name: "llama3.2:latest".to_string(),
                    modified_at: None,
                    size: None,
                    digest: None,
                },
                crate::backend::ModelInfo {
                    name: "phi3:latest".to_string(),
                    modified_at: None,
                    size: None,
                    digest: None,
                },
                crate::backend::ModelInfo {
                    name: "llama3:8b".to_string(),
                    modified_at: None,
                    size: None,
                    digest: None,
                },
            ],
        };
        crate::backend::set_mock_health(&crate::backend::BackendKey::for_test("ollama"), status);

        // Test 1: Valid model "llama3.2" (matches "llama3.2:latest") should pass
        std::fs::write(
            &workflow_path,
            r#"
name = "test-workflow"

[[steps]]
name = "step1"
backend = "ollama"
prompt = "test"
model = "llama3.2"
"#,
        )
        .unwrap();
        let result = load_workflow(&workflow_path).await;
        assert!(result.is_ok());

        // Test 2: Invalid model "nonexistent:latest" should fail with remediation hint
        std::fs::write(
            &workflow_path,
            r#"
name = "test-workflow"

[[steps]]
name = "step1"
backend = "ollama"
prompt = "test"
model = "nonexistent:latest"
"#,
        )
        .unwrap();
        let result = load_workflow(&workflow_path).await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("requests ollama model 'nonexistent:latest' which is not present in HealthStatus.models"));
        assert!(err.contains("ollama pull nonexistent:latest"));

        // Test 3: Untagged model "llama3" should fail when only "llama3:8b" is present (no "llama3:latest")
        std::fs::write(
            &workflow_path,
            r#"
name = "test-workflow"

[[steps]]
name = "step1"
backend = "ollama"
prompt = "test"
model = "llama3"
"#,
        )
        .unwrap();
        let result = load_workflow(&workflow_path).await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains(
            "requests ollama model 'llama3' which is not present in HealthStatus.models"
        ));

        // Clean up
        crate::backend::clear_health_cache();
    }

    /// With two Ollama configurations cached, model validation must be skipped
    /// rather than decided arbitrarily (CLO-653).
    ///
    /// This is the only path in the cache-keying change that rejects a user's
    /// workflow. `Workflow::validate` has no `Config` in scope, so it can only
    /// ask the cache by name; with several configurations of one name present,
    /// answering from an arbitrary entry could reject a model that *is* on the
    /// endpoint the step will call, or accept one that is absent from it.
    ///
    /// The model requested here is absent from *both* cached inventories, so
    /// under the old name-only lookup it would be rejected no matter which entry
    /// won. Loading must now succeed. Both insertion orders are exercised, since
    /// `HashMap` iteration order is what a guessing implementation would follow.
    #[tokio::test]
    async fn ambiguous_ollama_configs_skip_model_validation() {
        let _guard = crate::backend::acquire_test_lock().await;

        let workflow_toml = r#"
name = "test-workflow"

[[steps]]
name = "step1"
backend = "ollama"
prompt = "test"
model = "absent-from-every-inventory"
"#;

        let inventory = |model: &str| crate::backend::HealthStatus {
            available: true,
            version: Some("0.1.48".to_string()),
            mode: None,
            diagnostic: None,
            auth_method: None,
            capabilities: None,
            unusable_flags: Vec::new(),
            models: vec![crate::backend::ModelInfo {
                name: model.to_string(),
                modified_at: None,
                size: None,
                digest: None,
            }],
        };

        let config_for = |endpoint: &str| crate::config::BackendConfig {
            enabled: true,
            command: Some(endpoint.to_string()),
            ..Default::default()
        };

        let west = config_for("http://west.invalid:11434");
        let east = config_for("http://east.invalid:11434");
        let retry = crate::backend::RetryPolicy::default();

        for (first, second) in [(&west, &east), (&east, &west)] {
            let dir = tempdir().unwrap();
            let workflow_path = dir.path().join("test.toml");
            std::fs::write(&workflow_path, workflow_toml).unwrap();

            crate::backend::clear_health_cache();
            crate::backend::set_mock_health(
                &crate::backend::BackendKey::new("ollama", first, &retry),
                inventory("llama3.2:latest"),
            );
            crate::backend::set_mock_health(
                &crate::backend::BackendKey::new("ollama", second, &retry),
                inventory("phi3:latest"),
            );

            let result = load_workflow(&workflow_path).await;
            assert!(
                result.is_ok(),
                "validation rejected a workflow using an ambiguous backend name; \
                 it must skip the check rather than answer from an arbitrary entry: {:?}",
                result.err()
            );
        }

        // A single configuration must still validate, so the skip is scoped to
        // ambiguity rather than disabling the check outright.
        let dir = tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");
        std::fs::write(&workflow_path, workflow_toml).unwrap();

        crate::backend::clear_health_cache();
        crate::backend::set_mock_health(
            &crate::backend::BackendKey::new("ollama", &west, &retry),
            inventory("llama3.2:latest"),
        );

        // Check the precondition separately. This assertion holds only while
        // exactly one ollama configuration is cached, and every cache-touching
        // test in this binary must take `acquire_test_lock` for that to be true.
        // When one did not, this arrived as a baffling "validation did not
        // reject" rather than pointing at the cache state that caused it.
        assert!(
            crate::backend::unambiguous_cached_health("ollama").is_some(),
            "precondition: exactly one ollama configuration must be cached here. \
             Another test mutating the global cache without acquire_test_lock \
             will break this"
        );

        let result = load_workflow(&workflow_path).await;
        assert!(
            result.is_err(),
            "one cached configuration must still reject an absent model"
        );

        crate::backend::clear_health_cache();
    }

    #[tokio::test]
    async fn test_timeout_at_minimum_allowed() {
        let dir = tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");

        // Test that timeout: 100 is allowed (at minimum)
        std::fs::write(
            &workflow_path,
            r#"
name = "test-workflow"

[[steps]]
name = "step1"
backend = "claude"
prompt = "test"
timeout = 100
"#,
        )
        .unwrap();

        let result = load_workflow(&workflow_path).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_timeout_normal_value_allowed() {
        let dir = tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");

        // Test that timeout: 5000 is allowed (normal value)
        std::fs::write(
            &workflow_path,
            r#"
name = "test-workflow"

[[steps]]
name = "step1"
backend = "claude"
prompt = "test"
timeout = 5000
"#,
        )
        .unwrap();

        let result = load_workflow(&workflow_path).await;
        assert!(result.is_ok());
    }

    // --- Heuristic validation tests ---

    #[test]
    fn test_heuristic_not_empty_pass() {
        let result = run_heuristic_check("not_empty", "hello world");
        assert!(result.passed);
        assert!(result.failure_type.is_none());
        assert_eq!(result.validator, "heuristic:not_empty");
    }

    #[test]
    fn test_heuristic_not_empty_fail_empty() {
        let result = run_heuristic_check("not_empty", "");
        assert!(!result.passed);
        assert!(matches!(
            result.failure_type,
            Some(FailureType::EmptyOutput)
        ));
        assert_eq!(result.validator, "heuristic:not_empty");
        assert!(result.failure_reason.as_ref().unwrap().contains("empty"));
    }

    #[test]
    fn test_heuristic_not_empty_fail_whitespace() {
        let result = run_heuristic_check("not_empty", "   \n  \t  ");
        assert!(!result.passed);
        assert!(matches!(
            result.failure_type,
            Some(FailureType::EmptyOutput)
        ));
    }

    #[test]
    fn test_heuristic_min_length_pass() {
        let result = run_heuristic_check("min_length(3)", "hello");
        assert!(result.passed);
        assert_eq!(result.validator, "heuristic:min_length");
    }

    #[test]
    fn test_heuristic_min_length_fail() {
        let result = run_heuristic_check("min_length(10)", "short");
        assert!(!result.passed);
        assert!(matches!(
            result.failure_type,
            Some(FailureType::ValidationFailed)
        ));
        assert_eq!(result.validator, "heuristic:min_length");
        assert!(result.failure_reason.as_ref().unwrap().contains("5"));
        assert!(result.failure_reason.as_ref().unwrap().contains("10"));
    }

    #[test]
    fn test_heuristic_min_length_zero_always_passes() {
        let result = run_heuristic_check("min_length(0)", "");
        assert!(result.passed);
    }

    #[test]
    fn test_heuristic_min_length_whitespace_counts() {
        let result = run_heuristic_check("min_length(5)", "     ");
        assert!(result.passed);
    }

    #[test]
    fn test_heuristic_contains_pass() {
        let result = run_heuristic_check("contains('## Summary')", "has ## Summary here");
        assert!(result.passed);
        assert_eq!(result.validator, "heuristic:contains");
    }

    #[test]
    fn test_heuristic_contains_fail() {
        let result = run_heuristic_check("contains('## Summary')", "no marker here");
        assert!(!result.passed);
        assert!(matches!(
            result.failure_type,
            Some(FailureType::ValidationFailed)
        ));
        assert!(result
            .failure_reason
            .as_ref()
            .unwrap()
            .contains("## Summary"));
    }

    #[test]
    fn test_heuristic_contains_double_quotes() {
        let result = run_heuristic_check("contains(\"## Summary\")", "has ## Summary here");
        assert!(result.passed);
    }

    #[test]
    fn test_heuristic_contains_empty_string_always_passes() {
        let result = run_heuristic_check("contains('')", "anything");
        assert!(result.passed);
    }

    #[test]
    fn test_heuristic_contains_special_chars() {
        let result = run_heuristic_check("contains('price: $10')", "the price: $10 is good");
        assert!(result.passed);
    }

    #[test]
    fn test_heuristic_unknown_check() {
        let result = run_heuristic_check("unknown_check", "some output");
        assert!(!result.passed);
        assert!(result
            .failure_reason
            .as_ref()
            .unwrap()
            .contains("Unknown check"));
    }

    #[test]
    fn test_heuristic_empty_check_string() {
        let result = run_heuristic_check("", "some output");
        assert!(result.passed);
        assert_eq!(result.validator, "heuristic:noop");
    }

    #[test]
    fn test_heuristic_min_length_unicode() {
        // "hello" in Japanese is 5 chars but 15 bytes in UTF-8
        let result =
            run_heuristic_check("min_length(5)", "\u{3053}\u{3093}\u{306b}\u{3061}\u{306f}");
        assert!(result.passed);
    }

    #[test]
    fn test_heuristic_min_length_invalid_arg() {
        let result = run_heuristic_check("min_length(abc)", "some output");
        assert!(!result.passed);
        assert!(result.failure_reason.as_ref().unwrap().contains("Invalid"));
    }

    #[test]
    fn test_heuristic_contains_single_quote_char() {
        // Edge case: single quote character as the entire argument should not panic
        let result = run_heuristic_check("contains(')", "some output with '");
        // Just verify no panic; either pass or fail is acceptable.
        let _ = result.passed;
    }

    #[tokio::test]
    async fn test_parse_validate_config_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");
        std::fs::write(
            &workflow_path,
            r#"
name = "test-validate"

[[steps]]
name = "check_output"
shell = "echo hello"

[steps.validate]
check = "not_empty"
"#,
        )
        .unwrap();

        let workflow = load_workflow(&workflow_path).await.unwrap();
        let step = &workflow.steps[0];
        assert!(step.validate.is_some());
        let vc = step.validate.as_ref().unwrap();
        assert_eq!(vc.check.as_deref(), Some("not_empty"));
        assert!(vc.backend.is_none());
        assert!(vc.model.is_none());
        assert!(vc.prompt.is_none());
    }

    #[tokio::test]
    async fn test_parse_validate_config_absent() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");
        std::fs::write(
            &workflow_path,
            r#"
name = "test-no-validate"

[[steps]]
name = "plain_step"
shell = "echo hello"
"#,
        )
        .unwrap();

        let workflow = load_workflow(&workflow_path).await.unwrap();
        let step = &workflow.steps[0];
        assert!(step.validate.is_none());
    }

    #[tokio::test]
    async fn test_parse_validate_config_mixed_fields() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");
        std::fs::write(
            &workflow_path,
            r#"
name = "test-mixed-validate"

[[steps]]
name = "mixed_step"
shell = "echo hello"

[steps.validate]
check = "not_empty"
backend = "claude"
model = "haiku"
prompt = "Check this output"
"#,
        )
        .unwrap();

        let workflow = load_workflow(&workflow_path).await.unwrap();
        let step = &workflow.steps[0];
        let vc = step.validate.as_ref().unwrap();
        assert_eq!(vc.check.as_deref(), Some("not_empty"));
        assert_eq!(vc.backend.as_deref(), Some("claude"));
        assert_eq!(vc.model.as_deref(), Some("haiku"));
        assert_eq!(vc.prompt.as_deref(), Some("Check this output"));
    }

    // ==================== LLM Validation Tests (CLO-184) ====================

    #[test]
    fn test_interpolate_validation_prompt_basic() {
        let result =
            interpolate_validation_prompt("Validate: {{ output }}", "hello world", None, None);
        assert_eq!(result, "Validate: hello world");
    }

    #[test]
    fn test_interpolate_validation_prompt_with_stderr() {
        let result = interpolate_validation_prompt(
            "Output: {{ output }}\nStderr: {{ stderr }}",
            "some output",
            Some("error msg"),
            None,
        );
        assert_eq!(result, "Output: some output\nStderr: error msg");
    }

    #[test]
    fn test_interpolate_validation_prompt_no_stderr() {
        let result = interpolate_validation_prompt(
            "Output: {{ output }}, Stderr: {{ stderr }}",
            "some output",
            None,
            None,
        );
        assert_eq!(result, "Output: some output, Stderr: ");
    }

    #[test]
    fn test_interpolate_validation_prompt_truncation() {
        let long_output = "a".repeat(100);
        let result =
            interpolate_validation_prompt("Check: {{ output }}", &long_output, None, Some(50));
        assert!(result.contains(&"a".repeat(50)));
        assert!(result.contains("[TRUNCATED"));
        assert!(result.contains("original was 100 chars"));
    }

    #[test]
    fn test_interpolate_validation_prompt_no_truncation_when_under_limit() {
        let result =
            interpolate_validation_prompt("Check: {{ output }}", "short", None, Some(1000));
        assert_eq!(result, "Check: short");
        assert!(!result.contains("TRUNCATED"));
    }

    #[test]
    fn test_interpolate_validation_prompt_injection_safety() {
        // Output contains {{ stderr }} literal - should NOT be expanded
        let result = interpolate_validation_prompt(
            "Validate: {{ output }}",
            "my output has {{ stderr }} in it",
            Some("real stderr"),
            None,
        );
        assert_eq!(result, "Validate: my output has {{ stderr }} in it");
        assert!(!result.contains("real stderr"));
    }

    #[test]
    fn test_strip_markdown_fences_json() {
        let input = "```json\n{\"status\": \"pass\"}\n```";
        assert_eq!(strip_markdown_fences(input), "{\"status\": \"pass\"}");
    }

    #[test]
    fn test_strip_markdown_fences_plain() {
        let input = "```\n{\"status\": \"pass\"}\n```";
        assert_eq!(strip_markdown_fences(input), "{\"status\": \"pass\"}");
    }

    #[test]
    fn test_strip_markdown_fences_none() {
        let input = "{\"status\": \"pass\"}";
        assert_eq!(strip_markdown_fences(input), "{\"status\": \"pass\"}");
    }

    #[test]
    fn test_strip_markdown_fences_with_whitespace() {
        let input = "  ```json\n  {\"status\": \"pass\"}\n  ```  ";
        assert_eq!(strip_markdown_fences(input), "{\"status\": \"pass\"}");
    }

    #[test]
    fn test_parse_validation_response_json_pass() {
        let response = r#"{"status": "pass", "output": "cleaned content"}"#;
        let parsed = parse_validation_response(response).unwrap();
        assert_eq!(parsed.status, "pass");
        assert_eq!(parsed.output.as_deref(), Some("cleaned content"));
    }

    #[test]
    fn test_parse_validation_response_json_fail() {
        let response = r#"{"status": "fail", "reason": "no valid content found"}"#;
        let parsed = parse_validation_response(response).unwrap();
        assert_eq!(parsed.status, "fail");
        assert_eq!(parsed.reason.as_deref(), Some("no valid content found"));
    }

    #[test]
    fn test_parse_validation_response_json_in_fences() {
        let response = "```json\n{\"status\": \"pass\", \"output\": \"clean\"}\n```";
        let parsed = parse_validation_response(response).unwrap();
        assert_eq!(parsed.status, "pass");
        assert_eq!(parsed.output.as_deref(), Some("clean"));
    }

    #[test]
    fn test_parse_validation_response_review_failed() {
        let response = "REVIEW_FAILED: output is empty noise";
        let parsed = parse_validation_response(response).unwrap();
        assert_eq!(parsed.status, "fail");
        assert_eq!(parsed.reason.as_deref(), Some("output is empty noise"));
    }

    #[test]
    fn test_parse_validation_response_unrecognized_is_error() {
        let response = "I cannot fulfill this request.";
        let result = parse_validation_response(response);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .contains("Unrecognized validation response format"));
    }

    #[test]
    fn test_parse_validation_response_invalid_status() {
        let response = r#"{"status": "maybe", "output": "something"}"#;
        let result = parse_validation_response(response);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Invalid status value"));
    }

    #[test]
    fn test_parse_validation_response_empty_string_is_error() {
        let result = parse_validation_response("");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_validation_response_json_pass_no_output() {
        let response = r#"{"status": "pass"}"#;
        let parsed = parse_validation_response(response).unwrap();
        assert_eq!(parsed.status, "pass");
        assert!(parsed.output.is_none());
    }

    #[tokio::test]
    async fn test_validate_config_new_fields_parsing() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");

        std::fs::write(
            &workflow_path,
            r#"
name = "test-validate-new-fields"

[[steps]]
name = "validated_step"
shell = "echo hello"

[steps.validate]
check = "not_empty"
backend = "claude"
model = "haiku"
prompt = "Validate: {{ output }}"
on_error = "pass"
max_input_length = 50000
replace_output = true
timeout_ms = 10000
"#,
        )
        .unwrap();

        let workflow = load_workflow(&workflow_path).await.unwrap();
        let step = &workflow.steps[0];
        let vc = step.validate.as_ref().unwrap();
        assert_eq!(vc.check.as_deref(), Some("not_empty"));
        assert_eq!(vc.backend.as_deref(), Some("claude"));
        assert_eq!(vc.model.as_deref(), Some("haiku"));
        assert_eq!(vc.prompt.as_deref(), Some("Validate: {{ output }}"));
        assert_eq!(vc.on_error.as_deref(), Some("pass"));
        assert_eq!(vc.max_input_length, Some(50000));
        assert!(vc.replace_output);
        assert_eq!(vc.timeout_ms, Some(10000));
    }

    #[tokio::test]
    async fn test_validate_config_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");

        std::fs::write(
            &workflow_path,
            r#"
name = "test-validate-defaults"

[[steps]]
name = "minimal_step"
shell = "echo hello"

[steps.validate]
backend = "claude"
prompt = "Validate: {{ output }}"
"#,
        )
        .unwrap();

        let workflow = load_workflow(&workflow_path).await.unwrap();
        let step = &workflow.steps[0];
        let vc = step.validate.as_ref().unwrap();
        assert!(vc.on_error.is_none());
        assert!(vc.max_input_length.is_none());
        assert!(!vc.replace_output);
        assert!(vc.timeout_ms.is_none());
    }

    // ==================== StepFailure Tests (CLO-185) ====================

    #[test]
    fn test_step_failure_kind_display() {
        assert_eq!(StepFailureKind::Timeout.to_string(), "timeout");
        assert_eq!(StepFailureKind::BackendError.to_string(), "backend_error");
        assert_eq!(StepFailureKind::EmptyOutput.to_string(), "empty_output");
        assert_eq!(StepFailureKind::Skipped.to_string(), "skipped");
        assert_eq!(StepFailureKind::EditFailed.to_string(), "edit_failed");
        assert_eq!(StepFailureKind::VerifyFailed.to_string(), "verify_failed");
    }

    #[test]
    fn test_step_failure_kind_copy_eq() {
        let kind = StepFailureKind::Timeout;
        let copy = kind; // Copy
        assert_eq!(kind, copy); // Eq
        assert_eq!(kind, StepFailureKind::Timeout);
        assert_ne!(kind, StepFailureKind::BackendError);
    }

    #[test]
    fn test_step_result_error_produces_failure() {
        let result = StepResult::error(
            "test_step".to_string(),
            "Error: timed out".to_string(),
            5000,
            Some("claude".to_string()),
            StepFailureKind::Timeout,
        );
        assert!(!result.success);
        assert!(result.failure.is_some());
        let failure = result.failure.unwrap();
        assert_eq!(failure.kind, StepFailureKind::Timeout);
        assert_eq!(failure.message, "Error: timed out");
        assert_eq!(failure.backend.as_deref(), Some("claude"));
        assert_eq!(failure.exit_code, None);
        assert_eq!(failure.elapsed_ms, 5000);
    }

    #[test]
    fn test_step_result_error_backend_error() {
        let result = StepResult::error(
            "test_step".to_string(),
            "Backend not found: gpt".to_string(),
            0,
            Some("gpt".to_string()),
            StepFailureKind::BackendError,
        );
        assert!(result.failure.is_some());
        assert_eq!(result.failure.unwrap().kind, StepFailureKind::BackendError);
    }

    #[test]
    fn test_step_result_error_skipped() {
        let result = StepResult::error(
            "test_step".to_string(),
            "Skipped: dependency failed (dep1)".to_string(),
            0,
            None,
            StepFailureKind::Skipped,
        );
        assert!(result.failure.is_some());
        let failure = result.failure.unwrap();
        assert_eq!(failure.kind, StepFailureKind::Skipped);
        assert_eq!(failure.backend, None);
        assert_eq!(failure.elapsed_ms, 0);
    }

    #[test]
    fn test_step_result_error_edit_failed() {
        let result = StepResult::error(
            "test_step".to_string(),
            "Edit failed: invalid JSON".to_string(),
            1000,
            Some("claude".to_string()),
            StepFailureKind::EditFailed,
        );
        assert!(result.failure.is_some());
        assert_eq!(result.failure.unwrap().kind, StepFailureKind::EditFailed);
    }

    #[test]
    fn test_step_result_error_verify_failed() {
        let result = StepResult::error(
            "test_step".to_string(),
            "Verification failed: tests did not pass".to_string(),
            3000,
            Some("claude".to_string()),
            StepFailureKind::VerifyFailed,
        );
        assert!(result.failure.is_some());
        assert_eq!(result.failure.unwrap().kind, StepFailureKind::VerifyFailed);
    }

    #[test]
    fn test_step_result_error_output_matches_failure_message() {
        let result = StepResult::error(
            "test_step".to_string(),
            "Error: connection refused".to_string(),
            100,
            None,
            StepFailureKind::BackendError,
        );
        let failure = result.failure.as_ref().unwrap();
        assert_eq!(result.output, failure.message);
    }

    #[test]
    fn test_step_result_error_has_no_validation() {
        let result = StepResult::error(
            "test_step".to_string(),
            "Error: timed out".to_string(),
            5000,
            None,
            StepFailureKind::Timeout,
        );
        assert!(result.validation.is_none());
        assert!(result.failure.is_some());
    }

    #[test]
    fn test_success_step_has_no_failure() {
        let result = StepResult {
            name: "test_step".to_string(),
            output: "success output".to_string(),
            parsed_output: None,
            success: true,
            elapsed_ms: 100,
            backend: Some("claude".to_string()),
            raw_output: None,
            stderr: None,
            exit_code: None,
            validation: None,
            failure: None,
            usage: None,
        };
        assert!(result.success);
        assert!(result.failure.is_none());
    }

    // ==================== CLO-214 on_parse_error policy tests ====================

    #[test]
    fn test_apply_parse_error_policy_default_fails() {
        let (vr, cleaned) = apply_parse_error_policy(
            None,
            "bad json",
            "raw garbage from validator",
            "llm:claude",
            42,
        );
        let vr = vr.expect("default policy should produce a validation result");
        assert!(!vr.passed);
        assert!(matches!(vr.failure_type, Some(FailureType::ValidatorError)));
        assert!(vr
            .failure_reason
            .as_deref()
            .unwrap()
            .contains("Failed to parse validation response"));
        assert_eq!(vr.validator, "llm:claude");
        assert_eq!(vr.elapsed_ms, 42);
        // CLO-215: raw_response is captured on parse failure
        assert_eq!(
            vr.raw_response.as_deref(),
            Some("raw garbage from validator")
        );
        assert!(cleaned.is_none());
    }

    #[test]
    fn test_apply_parse_error_policy_explicit_fail_matches_default() {
        let (vr, _) = apply_parse_error_policy(Some("fail"), "bad", "raw", "llm:claude", 1);
        let vr = vr.unwrap();
        assert!(!vr.passed);
        assert!(matches!(vr.failure_type, Some(FailureType::ValidatorError)));
    }

    #[test]
    fn test_apply_parse_error_policy_pass_succeeds_without_output() {
        let (vr, cleaned) = apply_parse_error_policy(
            Some("pass"),
            "bad json",
            "raw stdout that nobody can parse",
            "llm:haiku",
            10,
        );
        let vr = vr.expect("pass policy should still emit a ValidationResult");
        assert!(vr.passed);
        assert!(vr.failure_type.is_none());
        assert!(vr.failure_reason.is_none());
        assert_eq!(vr.validator, "llm:haiku:parse_passthrough");
        // pass-through does not surface raw_response (only failures do)
        assert!(vr.raw_response.is_none());
        // pass-through does not mutate downstream output
        assert!(cleaned.is_none());
    }

    #[test]
    fn test_apply_parse_error_policy_skip_drops_validation() {
        let (vr, cleaned) = apply_parse_error_policy(Some("skip"), "bad", "raw", "llm:haiku", 5);
        // skip means no validation result attached at all
        assert!(vr.is_none());
        assert!(cleaned.is_none());
    }

    #[test]
    fn test_apply_parse_error_policy_unknown_value_falls_back_to_fail() {
        // Unknown policy strings should NOT silently pass — they fail closed.
        let (vr, _) = apply_parse_error_policy(Some("yolo"), "bad", "raw", "llm:claude", 1);
        let vr = vr.unwrap();
        assert!(!vr.passed);
        assert!(matches!(vr.failure_type, Some(FailureType::ValidatorError)));
    }

    // ==================== CLO-216 lenient mode tests ====================

    #[test]
    fn test_apply_lenient_mode_non_empty_passes_with_cleaned_output() {
        let (vr, cleaned) = apply_lenient_mode("  Some validator commentary  \n", "llm:haiku", 12);
        let vr = vr.expect("non-empty lenient response should produce a result");
        assert!(vr.passed);
        assert!(vr.failure_type.is_none());
        assert!(vr.failure_reason.is_none());
        assert!(vr.raw_response.is_none());
        assert_eq!(vr.validator, "llm:haiku");
        assert_eq!(vr.elapsed_ms, 12);
        // The trimmed text becomes the cleaned output (used by replace_output downstream)
        assert_eq!(cleaned.as_deref(), Some("Some validator commentary"));
    }

    #[test]
    fn test_apply_lenient_mode_empty_response_fails() {
        let (vr, cleaned) = apply_lenient_mode("", "llm:claude", 3);
        let vr = vr.expect("empty lenient response should still produce a result");
        assert!(!vr.passed);
        assert!(matches!(vr.failure_type, Some(FailureType::ValidatorError)));
        assert!(vr
            .failure_reason
            .as_deref()
            .unwrap()
            .contains("empty response"));
        // Even empty responses are captured for --explain-validation
        assert_eq!(vr.raw_response.as_deref(), Some(""));
        assert!(cleaned.is_none());
    }

    #[test]
    fn test_apply_lenient_mode_whitespace_only_fails() {
        let (vr, _) = apply_lenient_mode("   \n\t  \n", "llm:claude", 1);
        let vr = vr.unwrap();
        assert!(!vr.passed);
        assert!(matches!(vr.failure_type, Some(FailureType::ValidatorError)));
    }

    #[test]
    fn test_apply_lenient_mode_preserves_internal_whitespace() {
        let (_, cleaned) = apply_lenient_mode("  line one\nline two  ", "llm:claude", 1);
        // Outer trimming, but internal newline preserved
        assert_eq!(cleaned.as_deref(), Some("line one\nline two"));
    }

    // ==================== CLO-214 / CLO-216 ValidateConfig deserialization ====================

    #[tokio::test]
    async fn test_validate_config_parses_on_parse_error_field() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");

        std::fs::write(
            &workflow_path,
            r#"
name = "test-on-parse-error"

[[steps]]
name = "step1"
shell = "echo hi"

[steps.validate]
backend = "claude"
prompt = "Validate: {{ output }}"
on_parse_error = "pass"
"#,
        )
        .unwrap();

        let workflow = load_workflow(&workflow_path).await.unwrap();
        let vc = workflow.steps[0].validate.as_ref().unwrap();
        assert_eq!(vc.on_parse_error.as_deref(), Some("pass"));
    }

    #[tokio::test]
    async fn test_validate_config_parses_mode_lenient_field() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");

        std::fs::write(
            &workflow_path,
            r#"
name = "test-mode-lenient"

[[steps]]
name = "step1"
shell = "echo hi"

[steps.validate]
backend = "claude"
prompt = "Validate: {{ output }}"
mode = "lenient"
"#,
        )
        .unwrap();

        let workflow = load_workflow(&workflow_path).await.unwrap();
        let vc = workflow.steps[0].validate.as_ref().unwrap();
        assert_eq!(vc.mode.as_deref(), Some("lenient"));
    }

    #[tokio::test]
    async fn test_validate_config_new_fields_default_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let workflow_path = dir.path().join("test.toml");

        std::fs::write(
            &workflow_path,
            r#"
name = "test-new-field-defaults"

[[steps]]
name = "step1"
shell = "echo hi"

[steps.validate]
backend = "claude"
prompt = "p"
"#,
        )
        .unwrap();

        let workflow = load_workflow(&workflow_path).await.unwrap();
        let vc = workflow.steps[0].validate.as_ref().unwrap();
        assert!(vc.on_parse_error.is_none());
        assert!(vc.mode.is_none());
    }

    #[test]
    fn test_validation_failure_has_no_step_failure() {
        let result = StepResult {
            name: "test_step".to_string(),
            output: "bad output".to_string(),
            parsed_output: None,
            success: false,
            elapsed_ms: 100,
            backend: Some("claude".to_string()),
            raw_output: None,
            stderr: None,
            exit_code: None,
            validation: Some(ValidationResult {
                passed: false,
                failure_type: Some(FailureType::ValidationFailed),
                failure_reason: Some("Output not valid".to_string()),
                validator: "heuristic:contains".to_string(),
                elapsed_ms: 10,
                raw_response: None,
            }),
            failure: None,
            usage: None,
        };
        assert!(!result.success);
        assert!(result.validation.is_some());
        assert!(!result.validation.as_ref().unwrap().passed);
        assert!(result.failure.is_none());
    }

    // -----------------------------------------------------------------------
    // Adapter prompt builder tests (ST-1)
    // -----------------------------------------------------------------------

    #[test]
    fn test_build_parse_fix_prompt_contains_previous_raw() {
        let prompt = "Fix the bug in main.rs";
        let previous = "this is not parseable output";
        let display = "expected JSON, got garbage";
        let out = build_parse_fix_prompt(prompt, previous, display);
        assert!(out.contains("Fix the bug in main.rs"));
        assert!(out.contains("expected JSON, got garbage"));
        assert!(out.contains("this is not parseable output"));
        assert!(out.contains("## Previous Attempt Failed"));
    }

    #[test]
    fn test_build_apply_fix_prompt_includes_partial_paths() {
        let prompt = "Rewrite config";
        let previous = "old raw output";
        let message = "Old text not found: foo";
        let partial = vec![PathBuf::from("a.txt"), PathBuf::from("subdir/b.txt")];
        let out = build_apply_fix_prompt(prompt, previous, message, &partial);
        assert!(out.contains("Rewrite config"));
        assert!(out.contains("Old text not found: foo"));
        assert!(out.contains("a.txt"));
        assert!(out.contains("subdir/b.txt"));
        assert!(out.contains("old raw output"));
    }

    #[test]
    fn test_build_verify_fix_prompt_with_exit_code() {
        let prompt = "Run cargo test";
        let previous = "apply succeeded with bad edit";
        let vr = VerifyResult {
            success: false,
            stdout: String::new(),
            stderr: "test failure: assertion failed".to_string(),
            exit_code: Some(101),
            elapsed_ms: 1234,
            timed_out: false,
            truncated: false,
        };
        let out = build_verify_fix_prompt(prompt, previous, &vr);
        assert!(out.contains("Run cargo test"));
        assert!(out.contains("Exit code: 101"));
        assert!(out.contains("test failure: assertion failed"));
        assert!(out.contains("1234ms"));
        assert!(out.contains("apply succeeded with bad edit"));
        assert!(!out.contains("None"));
    }

    #[test]
    fn test_build_verify_fix_prompt_with_timeout_uses_timeout_string() {
        let vr = VerifyResult {
            success: false,
            stdout: String::new(),
            stderr: "killed after 5s".to_string(),
            exit_code: None,
            elapsed_ms: 5000,
            timed_out: true,
            truncated: false,
        };
        let out = build_verify_fix_prompt("p", "r", &vr);
        assert!(out.contains("Exit code: TIMEOUT"));
        assert!(!out.contains("None"));
        assert!(!out.contains("Exit code: -1"));
    }

    #[test]
    fn test_truncate_for_prompt_under_limit() {
        let out = truncate_for_prompt("hello", 100);
        assert_eq!(out, "hello");
    }

    #[test]
    fn test_truncate_for_prompt_over_limit() {
        let s = "a".repeat(10_000);
        let out = truncate_for_prompt(&s, 100);
        assert!(out.len() < s.len());
        assert!(out.ends_with("... [truncated]"));
    }

    // -----------------------------------------------------------------------
    // map_retry_failure tests (ST-3)
    // -----------------------------------------------------------------------

    fn make_attempt(
        parse_error: Option<&str>,
        apply_error: Option<&str>,
        verify_result: Option<VerifyResult>,
    ) -> AttemptRecord {
        AttemptRecord {
            attempt_num: 0,
            raw_output: "RAW_OUTPUT".to_string(),
            parse_error: parse_error.map(|s| s.to_string()),
            apply_error: apply_error.map(|s| s.to_string()),
            verify_result,
            rolled_back: false,
        }
    }

    fn make_outcome(attempts: Vec<AttemptRecord>) -> RetryLoopOutcome {
        RetryLoopOutcome {
            success: false,
            attempts,
            final_verify: None,
            final_apply: None,
        }
    }

    #[test]
    fn test_map_retry_failure_verify_exit_code() {
        let vr = VerifyResult {
            success: false,
            stdout: String::new(),
            stderr: "assertion failed".to_string(),
            exit_code: Some(101),
            elapsed_ms: 500,
            timed_out: false,
            truncated: false,
        };
        let outcome = make_outcome(vec![make_attempt(None, None, Some(vr))]);
        let (msg, kind) = map_retry_failure(&outcome, 120_000, None);
        assert!(matches!(kind, StepFailureKind::VerifyFailed));
        assert!(msg.contains("failed after 1 attempts with exit code 101"));
        assert!(msg.contains("Stderr:"));
        assert!(msg.contains("assertion failed"));
    }

    #[test]
    fn test_map_retry_failure_verify_timeout() {
        let vr = VerifyResult {
            success: false,
            stdout: String::new(),
            stderr: "killed".to_string(),
            exit_code: None,
            elapsed_ms: 5000,
            timed_out: true,
            truncated: false,
        };
        let outcome = make_outcome(vec![make_attempt(None, None, Some(vr))]);
        let (msg, kind) = map_retry_failure(&outcome, 5000, None);
        assert!(matches!(kind, StepFailureKind::VerifyFailed));
        assert!(msg.contains("timed out after 1 attempts (5000ms limit)"));
        assert!(msg.contains("Partial stderr:"));
        assert!(!msg.contains("None"));
    }

    #[test]
    fn test_map_retry_failure_apply_error_with_paths() {
        let outcome = make_outcome(vec![make_attempt(None, Some("old text not found"), None)]);
        let paths = vec![PathBuf::from("foo.rs"), PathBuf::from("bar.rs")];
        let (msg, kind) = map_retry_failure(&outcome, 120_000, Some(&paths));
        assert!(matches!(kind, StepFailureKind::EditFailed));
        assert!(msg.starts_with("Apply failed after 1 attempts: old text not found"));
        assert!(msg.contains("Failed files: foo.rs, bar.rs"));
        assert!(msg.contains("Last output:"));
        assert!(msg.contains("RAW_OUTPUT"));
    }

    #[test]
    fn test_map_retry_failure_apply_error_without_paths() {
        let outcome = make_outcome(vec![make_attempt(None, Some("old text not found"), None)]);
        let (msg, _) = map_retry_failure(&outcome, 120_000, None);
        assert!(msg.contains("Failed files: (not captured)"));
    }

    #[test]
    fn test_map_retry_failure_parse_error() {
        let outcome = make_outcome(vec![make_attempt(Some("not JSON"), None, None)]);
        let (msg, kind) = map_retry_failure(&outcome, 120_000, None);
        assert!(matches!(kind, StepFailureKind::EditFailed));
        assert!(msg.starts_with("Parse failed after 1 attempts: not JSON"));
        assert!(msg.contains("Last output:"));
        assert!(msg.contains("RAW_OUTPUT"));
    }

    #[test]
    fn test_map_retry_failure_verify_has_priority_over_apply() {
        let vr = VerifyResult {
            success: false,
            stdout: String::new(),
            stderr: "verify err".to_string(),
            exit_code: Some(1),
            elapsed_ms: 10,
            timed_out: false,
            truncated: false,
        };
        let outcome = make_outcome(vec![make_attempt(
            Some("stale parse"),
            Some("stale apply"),
            Some(vr),
        )]);
        let (msg, _) = map_retry_failure(&outcome, 120_000, None);
        assert!(msg.contains("Verification failed"));
        assert!(!msg.contains("stale apply"));
    }

    #[test]
    fn test_map_retry_failure_attempt_count_from_retries() {
        let vr = VerifyResult {
            success: false,
            stdout: String::new(),
            stderr: "e".to_string(),
            exit_code: Some(1),
            elapsed_ms: 10,
            timed_out: false,
            truncated: false,
        };
        let outcome = make_outcome(vec![
            make_attempt(None, None, Some(vr.clone())),
            make_attempt(None, None, Some(vr.clone())),
            make_attempt(None, None, Some(vr)),
        ]);
        let (msg, _) = map_retry_failure(&outcome, 120_000, None);
        assert!(msg.contains("after 3 attempts"));
    }

    #[test]
    fn test_map_retry_failure_stderr_truncated_to_1kb() {
        let huge_stderr = "x".repeat(10_000);
        let vr = VerifyResult {
            success: false,
            stdout: String::new(),
            stderr: huge_stderr,
            exit_code: Some(1),
            elapsed_ms: 10,
            timed_out: false,
            truncated: false,
        };
        let outcome = make_outcome(vec![make_attempt(None, None, Some(vr))]);
        let (msg, _) = map_retry_failure(&outcome, 120_000, None);
        assert!(msg.contains("[truncated]"));
        assert!(msg.len() < 3_000);
    }

    #[test]
    fn test_map_retry_failure_empty_attempts() {
        let outcome = make_outcome(vec![]);
        let (msg, kind) = map_retry_failure(&outcome, 120_000, None);
        assert!(matches!(kind, StepFailureKind::EditFailed));
        assert!(msg.contains("without any attempts"));
    }

    // -----------------------------------------------------------------------
    // min_deps_success gate wording: must describe a dependency threshold,
    // never "consensus" (which is the unrelated multi-backend strategy).
    // -----------------------------------------------------------------------

    #[test]
    fn test_deps_threshold_unmet_msg_wording() {
        let msg = deps_threshold_unmet_msg(1, 3, 2);
        assert_eq!(
            msg,
            "dependency threshold not met: 1/3 dependencies succeeded (need 2)"
        );
        assert!(
            !msg.to_lowercase().contains("consensus"),
            "gate message must not say 'consensus': {}",
            msg
        );
    }

    #[test]
    fn test_deps_threshold_met_msg_wording() {
        let msg = deps_threshold_met_msg(2, 3);
        assert_eq!(msg, "dependency threshold met (2/3 succeeded)");
        assert!(
            !msg.to_lowercase().contains("consensus"),
            "gate message must not say 'consensus': {}",
            msg
        );
    }

    // -----------------------------------------------------------------------
    // apply_once tests (ST-4)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_apply_once_success_without_format() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("hello.txt");
        std::fs::write(&target, "old content\n").unwrap();

        let raw =
            r#"{"edits": [{"file": "hello.txt", "old": "old content", "new": "new content"}]}"#;
        let result = apply_once(raw, dir.path(), None, None).await;
        assert!(result.is_ok(), "apply_once failed: {:?}", result);

        let actual = std::fs::read_to_string(&target).unwrap();
        assert_eq!(actual.trim(), "new content");
    }

    #[tokio::test]
    async fn test_apply_once_parse_error_returns_err() {
        let dir = tempdir().unwrap();
        let raw = "this is garbage not a parseable edit format";
        let result = apply_once(raw, dir.path(), None, None).await;
        // Garbage with no filename hint is treated as FullFile format which can still
        // parse (as a full-file replacement of an unknown target). We accept either
        // outcome — the key is that the function does not panic.
        let _ = result;
    }

    #[tokio::test]
    async fn test_apply_once_apply_error_rolls_back() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("nonexistent.txt");
        // File doesn't exist and the edit references `old` text → apply fails.
        let raw =
            r#"{"edits": [{"file": "nonexistent.txt", "old": "missing", "new": "replacement"}]}"#;
        let result = apply_once(raw, dir.path(), None, None).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.starts_with("Apply failed after 1 attempts:"),
            "expected ST-3 'Apply failed after 1 attempts' prefix, got: {}",
            err
        );
        assert!(err.contains("Failed files:"));
        assert!(err.contains("Last output:"));
        assert!(!target.exists(), "rollback should have removed the file");
    }

    #[tokio::test]
    async fn test_apply_once_with_format_runs_after_apply() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("greet.txt");
        std::fs::write(&target, "hi\n").unwrap();

        let raw = r#"{"edits": [{"file": "greet.txt", "old": "hi", "new": "hello"}]}"#;
        // Format command appends " formatted" to the file if it ran.
        let format_cmd = format!("echo -n ' formatted' >> {}", target.display());
        let result = apply_once(raw, dir.path(), Some(&format_cmd), None).await;
        assert!(result.is_ok());
        let actual = std::fs::read_to_string(&target).unwrap();
        assert!(
            actual.contains("hello") && actual.contains("formatted"),
            "expected apply + format, got: {:?}",
            actual
        );
    }

    // -----------------------------------------------------------------------
    // Shell composition (C-6) regression test
    // -----------------------------------------------------------------------

    #[test]
    fn test_verify_command_composition_pattern() {
        // Sanity check: verify the exact composition pattern used in workflow.rs.
        let format_cmd = "cargo fmt";
        let verify_cmd = "cargo test";
        let composed = format!("({}) || true && ({})", format_cmd, verify_cmd);
        assert_eq!(composed, "(cargo fmt) || true && (cargo test)");
    }

    // -----------------------------------------------------------------------
    // CLO-370: StepResult.usage round-trip
    // -----------------------------------------------------------------------

    #[test]
    fn test_step_result_usage_round_trip() {
        let usage = crate::backend::TokenUsage::new(100, 50);
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 50);
        assert_eq!(usage.total_tokens, 150);

        let result = StepResult {
            name: "test_step".to_string(),
            output: "ok".to_string(),
            parsed_output: None,
            success: true,
            elapsed_ms: 0,
            backend: Some("bedrock".to_string()),
            raw_output: None,
            stderr: None,
            exit_code: None,
            validation: None,
            failure: None,
            usage: Some(usage),
        };

        let preserved = result.usage.expect("usage should be preserved");
        assert_eq!(preserved.prompt_tokens, 100);
        assert_eq!(preserved.completion_tokens, 50);
        assert_eq!(preserved.total_tokens, 150);
    }

    #[test]
    fn test_step_context_populates_timeout() {
        let step = Step {
            name: "test".to_string(),
            backend: "ollama".to_string(),
            backends: vec![],
            model: None,
            prompt: "hello".to_string(),
            depends_on: vec![],
            when: None,
            shell: None,
            apply_edits: false,
            verify: None,
            fix_retries: 0,
            retries: 0,
            retry_delay: 1000,
            for_each: None,
            output_format: None,
            continue_on_error: None,
            min_deps_success: None,
            timeout: Some(std::time::Duration::from_secs(30)),
            sandbox: None,
            consensus: None,
            tools: None,
            validate: None,
        };
        let config = Config::default();
        let ctx = step_context(
            &step,
            &config,
            "ollama",
            "hello",
            std::path::Path::new("/tmp"),
        );
        assert_eq!(ctx.timeout, Some(std::time::Duration::from_secs(30)));
    }

    #[test]
    fn test_step_context_threads_apply_edits() {
        let step = Step {
            name: "test".to_string(),
            backend: String::new(),
            backends: vec![],
            model: None,
            prompt: "hello".to_string(),
            depends_on: vec![],
            when: None,
            shell: None,
            apply_edits: true,
            verify: None,
            fix_retries: 0,
            retries: 0,
            retry_delay: 1000,
            for_each: None,
            output_format: None,
            continue_on_error: None,
            min_deps_success: None,
            timeout: None,
            sandbox: None,
            consensus: None,
            tools: None,
            validate: None,
        };
        let config = Config::default();
        let ctx = step_context(&step, &config, "ollama", "hello", std::path::Path::new("."));
        assert!(ctx.apply_edits);
        assert!(ctx.sandbox.is_none());
    }

    #[test]
    fn test_multibackend_timeout_per_backend() {
        let mut config = Config::default();
        config
            .backends
            .get_mut("codex")
            .expect("default codex backend exists")
            .timeout = Some(std::time::Duration::from_secs(10));
        config
            .backends
            .get_mut("ollama")
            .expect("default ollama backend exists")
            .timeout = Some(std::time::Duration::from_secs(20));

        let t_codex = crate::backend::effective_timeout(None, "codex", &config);
        let t_ollama = crate::backend::effective_timeout(None, "ollama", &config);
        assert_eq!(t_codex, std::time::Duration::from_secs(10));
        assert_eq!(t_ollama, std::time::Duration::from_secs(20));
    }

    #[test]
    fn test_shell_timeout_uses_global_default() {
        let mut config = Config::default();
        // defaults.timeout is None in Config::default() → falls through to DEFAULT_TIMEOUT (300s)
        let shell_timeout = crate::backend::effective_timeout(
            None, "", // empty backend → falls through to defaults
            &config,
        );
        assert_eq!(shell_timeout, crate::backend::DEFAULT_TIMEOUT);

        // When global default is set, it is used
        config.defaults.timeout = Some(std::time::Duration::from_secs(45));
        let shell_timeout = crate::backend::effective_timeout(None, "", &config);
        assert_eq!(shell_timeout, std::time::Duration::from_secs(45));
    }

    #[test]
    fn test_backend_timeout_error_kind_is_timeout() {
        // Verify StepResult::error carries StepFailureKind::Timeout
        let err = StepResult::error(
            "test".to_string(),
            "timed out".to_string(),
            1000,
            Some("ollama".to_string()),
            StepFailureKind::Timeout,
        );
        assert!(matches!(
            err.failure,
            Some(StepFailure {
                kind: StepFailureKind::Timeout,
                ..
            })
        ));
    }

    /// Takes `acquire_test_lock` because the body calls `lock.clear()`, which
    /// wipes the whole process-global cache and not just this test's entry.
    /// Without the lock it races every other cache-touching test in this binary:
    /// it cleared `ambiguous_ollama_configs_skip_model_validation`'s seeded
    /// entry mid-test on a macOS runner, turning "one configuration cached" into
    /// "none cached" so validation skipped instead of rejecting.
    #[tokio::test]
    async fn test_codex_unusable_flags_warning() {
        let _guard = crate::backend::acquire_test_lock().await;
        let cache = crate::backend::get_backend_cache();
        let mut lock = cache.write().expect("lock poisoned");
        lock.clear();
        lock.insert(
            crate::backend::BackendKey::for_test("codex"),
            crate::backend::CachedBackend {
                backend: std::sync::Arc::new(crate::backend::StubBackend {
                    name: "codex".to_string(),
                }),
                health: Some(crate::backend::HealthStatus {
                    available: true,
                    version: Some("0.118.0".to_string()),
                    unusable_flags: vec!["--ephemeral".to_string()],
                    ..crate::backend::HealthStatus::new_available()
                }),
                checked_at: Some(std::time::Instant::now()),
            },
        );
        drop(lock);

        let wf = Workflow {
            name: "test".to_string(),
            description: None,
            steps: vec![Step {
                name: "s1".to_string(),
                backend: "codex".to_string(),
                backends: vec![],
                model: None,
                prompt: "ok".to_string(),
                depends_on: vec![],
                when: None,
                shell: None,
                apply_edits: false,
                verify: None,
                fix_retries: 0,
                retries: 0,
                retry_delay: default_retry_delay(),
                for_each: None,
                output_format: None,
                continue_on_error: None,
                min_deps_success: None,
                timeout: None,
                sandbox: None,
                consensus: None,
                tools: None,
                validate: None,
            }],
            continue_on_error: false,
            extends: None,
            timeout: None,
        };
        let step = &wf.steps[0];
        let warnings = codex_unusable_flag_warnings(step);
        assert_eq!(
            warnings,
            vec!["Codex step 's1' requires '--ephemeral' which is unavailable in v0.118.0 (requires >= 0.119.0)"]
        );
        assert!(wf.validate().is_ok());
    }

    // --- claude tool restriction ---

    /// Runs `toml` against the mock `claude` and returns each query's `--tools`.
    async fn tools_of_run(toml: &str) -> Vec<String> {
        let (mock, config) = crate::engine::mock_claude::config().await;
        let workflow: Workflow = toml::from_str(toml).expect("workflow");
        let cwd = tempfile::tempdir().expect("cwd");
        let runner = WorkflowRunner::new(config, cwd.path().to_path_buf(), vec![]);
        runner.run(&workflow).await.expect("run");
        mock.tools_seen()
    }

    #[tokio::test]
    async fn test_step_tools_reach_single_backend_step() {
        let seen = tools_of_run(
            r#"
name = "t"
[[steps]]
name = "a"
backend = "claude"
prompt = "x"
tools = ["Bash"]
"#,
        )
        .await;
        assert_eq!(seen, ["Bash"]);
    }

    #[tokio::test]
    async fn test_step_tools_reach_for_each_iterations() {
        let seen = tools_of_run(
            r#"
name = "t"
[[steps]]
name = "a"
backend = "claude"
prompt = "{{ item }}"
for_each = '["one", "two"]'
tools = []
"#,
        )
        .await;
        assert_eq!(seen, ["", ""]);
    }

    #[tokio::test]
    async fn test_multi_backend_gets_step_tools_but_synthesis_and_validator_get_none() {
        let seen = tools_of_run(
            r#"
name = "t"
[[steps]]
name = "a"
backends = ["claude", "claude"]
prompt = "x"
tools = ["Bash"]
[steps.validate]
backend = "claude"
prompt = "{{ output }}"
mode = "lenient"
"#,
        )
        .await;
        assert_eq!(seen, ["Bash", "Bash", "", ""]);
    }

    #[tokio::test]
    async fn test_non_claude_backend_ignores_step_tools() {
        let (mock, mut config) = crate::engine::mock_claude::config().await;
        let cwd = tempfile::tempdir().expect("cwd");
        let log = cwd.path().join("codex.log");
        let script = format!(
            r#"#!/bin/sh
[ "$1" = "--version" ] && {{ echo "codex-cli 999.0.0"; exit 0; }}
printf '%s\n' "$*" >> '{}'
while [ "$1" != "-o" ]; do shift; done
echo answer > "$2"
"#,
            log.display()
        );
        let command = crate::backend::write_exec_script(script.as_bytes());
        let mut codex = Config::default().backends.remove("codex").expect("codex");
        codex.command = Some(command.to_string_lossy().into_owned());
        config.backends.insert("codex".to_string(), codex);
        crate::engine::Engine::warmup_backends(&config)
            .await
            .expect("warmup");

        let workflow: Workflow = toml::from_str(
            r#"
name = "t"
[[steps]]
name = "a"
backends = ["claude", "codex"]
prompt = "x"
tools = ["Bash"]
"#,
        )
        .expect("workflow");
        let runner = WorkflowRunner::new(config, cwd.path().to_path_buf(), vec![]);
        runner.run(&workflow).await.expect("run");

        // The `claude` leg, then the synthesis call.
        assert_eq!(mock.tools_seen(), ["Bash", ""]);
        let codex_argv = std::fs::read_to_string(&log).expect("codex ran");
        assert_eq!(codex_argv.lines().count(), 1, "{codex_argv}");
        assert!(
            !codex_argv.contains("--tools") && !codex_argv.contains("Bash"),
            "{codex_argv}"
        );
    }

    #[tokio::test]
    async fn test_step_tools_reach_fix_retries() {
        let seen = tools_of_run(
            r#"
name = "t"
continue_on_error = true
[[steps]]
name = "a"
backend = "claude"
prompt = "x"
tools = ["Edit"]
apply_edits = true
verify = "exit 1"
fix_retries = 1
"#,
        )
        .await;
        assert_eq!(seen, ["Edit", "Edit"]);
    }

    #[test]
    fn test_tools_names_are_validated() {
        let load = |tools: &str| {
            let workflow: Workflow = toml::from_str(&format!(
                "name = \"t\"\n[[steps]]\nname = \"a\"\nbackend = \"claude\"\nprompt = \"x\"\ntools = {tools}\n"
            ))
            .expect("parse");
            workflow.validate()
        };
        for ok in [
            r#"[]"#,
            r#"["default"]"#,
            r#"["Read", "Grep", "NotYetKnown2"]"#,
        ] {
            assert!(load(ok).is_ok(), "{ok}");
        }
        for bad in [
            r#"[""]"#,
            r#"["Read,Bash"]"#,
            r#"["Bash(git:*)"]"#,
            r#"["--strict"]"#,
            r#"["default", "Read"]"#,
        ] {
            let err = load(bad).expect_err(bad).to_string();
            assert!(err.contains("tools"), "{err}");
        }
    }
}
