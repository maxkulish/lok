# Spec Review: clo-1038

**Reviewer**: Codex via Ollama (glm-5.3:cloud)
**Reviewed**: 2026-12-20
**Pipeline**: lok spec-review

---

## 1. Problem Statement Assessment

The problem statement is clear, self-contained, and accurate.

- The current `ClaudeBackend::query_cli` really does invoke `claude -p --output-format text [--model M] -- <prompt>` with no tool restriction (`src/backend/claude.rs:233-294`).
- `ClaudeBackend::new` currently drops `BackendConfig.args` in CLI mode (`src/backend/claude.rs:78-88`), so the claim that configuration cannot fix the problem is correct.
- The spec correctly explains why `--tools ""` alone is insufficient: `claude --help:235-263` confirms both `--tools` and `--strict-mcp-config`, and the spec’s measured behavior shows MCP tools remain without the strict flag.
- The workflow impact is real: `design-draft` tells Claude to write a file (`design-draft.toml:59-73`, `.lok/prompts/design-draft-prompt.md:60`), and `pre-pr-validation` currently asks Claude to read the diff itself (`pre-pr-validation.toml:96-127`).

The main unresolved point is the default. The Linear title says “without tools by default,” but AC2 chooses `Read,Grep,Glob` and the spec leaves that as an “Open decision” (`spec:150-152`). That makes the document a strong draft, but not yet an approved spec.

## 2. Acceptance Criteria Review

**Strong**
- AC1, AC3, and AC4 are specific and testable.
- AC5 now names the reserved flags and requires visible warnings.
- AC6 fixes the argument-size problem by using `.lok/local/pre-pr.diff`, which is already ignored (` .gitignore:2`).
- AC8 fixes the previously missing `design-draft` break.
- AC9 gives `lok spawn` an explicit `default` tool set instead of silently losing write access.

**Gaps**
- The default tool policy is still marked as an open decision. The spec cannot be final until `Read,Grep,Glob` versus `--tools ""` is settled.
- AC5 names `get_backends` and consensus synthesis, but not the validation path. `run_llm_validation` can hide a backend-creation error when `on_error = "pass"` (`src/workflow.rs:846-875`, `998-1025`), so an invalid `args` value could still disappear.
- AC4 promises that `tools` applies to multi-backend steps, but the evaluation table only tests `for_each` and fix retries (`spec:127`).
- AC6 and AC9 have no explicit evaluation rows.
- AC1 says “every `claude` CLI call.” Read literally, that would also cover `claude --version` and `claude --help` used by `probe_cli` (`src/backend/claude.rs:441-470`). The intent is almost certainly “every Claude query call”; the wording should say so.
- The AC numbering is out of order: AC8 and AC9 appear before AC7 (`spec:63-68`). Cosmetic, but worth cleaning.

## 3. Constraints Check

**Aligned**
- The typed `StepContext.tools` field matches the established pattern of `sandbox` and `apply_edits` (`src/backend/context.rs:12-34`; `src/workflow.rs:284-306`).
- The proposed argv order protects the safety flags and prompt separator.
- Keeping `args` user-config-only matches CLO-632 and the documented config trust boundary (`README.md:503-541`).
- The “do not restrict tools by prompt text” constraint is correct.
- Rejecting `--tools`, `--mcp-config`, and `--` in `args` is the right minimal reserved set.
- The escalation rule for unexpected `Read`/`Grep`/`Glob` behavior is a useful safety valve.

**Concerns**
- Sub-task 1 does not name the non-Step context helper. CLO-372 explicitly threaded `StepContext` through the backend, conductor, spawn, team, and debate paths (`docs/PROJECT.md:78-79`), and those callers go through `step_context_for_backend` (`src/engine.rs:57-73`). The spec should either:
  - state that `None` means the Claude backend applies lok’s default, so all non-Step callers inherit it automatically, or
  - add `src/engine.rs` to the file list.
- The validation error path still needs the same visibility guarantee as `get_backends` and synthesis.
- The spec does not define what happens for mixed values such as `tools = ["default", "Bash"]`, or for invalid tool names. The CLI will probably reject some of these, but the spec should say whether lok validates them or lets the CLI fail.

## 4. Decomposition Quality

**Well-scoped**
- The four sub-tasks are appropriately sized and mostly independent.
- The dependency order is sensible: context plumbing before argv construction; workflow and documentation changes can proceed independently.
- The chosen files are mostly correct.

**Issues**
- Sub-task 1 should explicitly cover the non-Step path or state that `None` inheritance makes it unnecessary.
- Sub-task 1 should clarify how `lok spawn` passes `default` through `step_context_for_backend`, since `spawn.rs:173-176` and `285-288` currently call that helper directly.
- Sub-task 3 covers the right workflows, but the evaluation plan does not yet test all of them.
- No sub-task explicitly covers a TOML round-trip test for the new `tools` field.

## 5. Evaluation Coverage

**Covered**
- AC1: default argv.
- AC2: real edit attempt leaves `git status` unchanged.
- AC3: validation and synthesis forced to no tools.
- AC4: named, empty, and `default` tool values.
- AC5: reserved `args` and dangling-flag ordering.
- AC7: rs-wisper workflows.
- AC8: `design-draft`.

**Gaps**
- No test for multi-backend `tools` propagation, despite AC4 promising it.
- No test for AC6’s new `.lok/local/pre-pr.diff` flow.
- No test for AC9’s `lok spawn` `default` behavior.
- No test that the reserved-`args` warning is visible in `get_backends`, consensus synthesis, and validation with `on_error = "pass"`.
- No TOML parse/round-trip test for `Step.tools`.

## 6. Codebase Alignment

**Violations**
- No structural violation of the `Backend` trait contract. `Backend::query(StepContext)` is the correct place to carry the new field.
- No conflict with `BackendError`; `ClaudeBackend::new` already returns `anyhow::Result`, and `BackendError::Config` exists for query-time configuration failures if needed.
- No conflict with the cache key design: `BackendKey` already includes the full `BackendConfig`, so different `args` produce distinct instances.

**Alignment**
- The spec follows the existing `StepContext` and `Step` extension patterns.
- The proposed `StepContext.tools: Option<&[String]>` / `Step.tools: Option<Vec<String>>` split is consistent with the current borrow and ownership model.
- `RetryExecutor` forwards the context unchanged (`src/backend/retry.rs:100-159`), so the field will flow through retries automatically.
- The workflow changes align with the real files: `pre-pr-validation` currently lacks a diff-file step, and `design-draft` currently lacks a `tools` line.
- `claude --help:235-263` confirms that `--tools ""`, `--tools default`, and `--strict-mcp-config` are supported on the measured CLI version.

## 7. Blind Spots

- **Read-only exfiltration:** `Read`, `Grep`, and `Glob` cannot edit the worktree, but they can still inspect arbitrary files reachable from the workspace and include their contents in the response. The spec should acknowledge this residual risk or point to a separate security decision.
- **Mixed tool values:** behavior for `["default", "Bash"]`, invalid names, and empty strings inside the array is unspecified.
- **Health probes:** AC1 should distinguish query calls from `--version`/`--help`.
- **Validation error visibility:** the `on_error = "pass"` path can still hide a bad `args` value.
- **Hooks:** the spec correctly marks them out of scope, but the README should make that limitation very explicit.
- **Backward compatibility:** older lok versions will silently ignore `tools`; the spec documents this, which is good.
- **Non-Claude backends:** the edge case is covered, but no test is listed for it.

## 8. Verdict

NEEDS_REVISION

## 9. Actionable Feedback

1. **Close the default-tools decision.** Either change AC2 to `--tools ""` and update every read-dependent workflow/command, or keep `Read,Grep,Glob` and remove the “Open decision” section. The spec cannot be approved while this remains open.
2. **Clarify non-Step inheritance.** State that `StepContext.tools = None` means the Claude backend applies lok’s default, or add `src/engine.rs` / `step_context_for_backend` to sub-task 1.
3. **Extend AC5 to validation.** Require the reserved-`args` error to remain visible even when `validate.on_error = "pass"`, and add a test for it.
4. **Add the missing evaluation rows:** multi-backend `tools`, AC6’s diff-file flow, AC9’s `spawn` default, and warning propagation.
5. **Tighten AC1** to “every Claude query call,” or explicitly include `--version`/`--help` if that is really intended.
6. **Define the `tools` value grammar:** whether `default` may be mixed with names, and whether invalid names are rejected by lok or by the CLI.
7. **Document the residual read-only exfiltration risk** in the README or as a separate security note.
8. **Fix the AC numbering order** so AC7 appears before AC8 and AC9.
