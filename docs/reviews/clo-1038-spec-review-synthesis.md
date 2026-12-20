# Spec Review Synthesis: clo-1038

**Synthesized**: 2026-12-20
**Pipeline**: lok spec-review

---

# Spec Review Synthesis: CLO-1038

**Sources:** only the Ollama review is valid. The Claude fallback was skipped because Ollama succeeded; it did not fail. Every finding below therefore comes from one reviewer, with no cross-check. I did not check the findings against the spec or the code.

## Agreement (High Confidence)
| # | Finding | Severity |
|---|---------|----------|
| - | None: agreement needs at least two valid reviews | - |

## Disagreement (Needs Human Decision)
| # | Topic | Ollama Position | Claude Position |
|---|-------|-----------------|-----------------|
| - | None between reviewers | - | Skipped |

Ollama did raise one open question that needs a human decision: the default tool policy (finding 1).

## Novel Insights (Single Reviewer)
| # | Finding | Source | Severity |
|---|---------|--------|----------|
| 1 | The default tool policy is unresolved. The Linear title says "without tools by default", AC2 chooses `Read,Grep,Glob`, and the spec still lists this as an "Open decision" (`spec:150-152`). | Ollama | High |
| 2 | AC5 does not cover the validation path. `run_llm_validation` can hide a backend-creation error when `on_error = "pass"` (`src/workflow.rs:846-875`, `998-1025`), so an invalid `args` value can go unnoticed. | Ollama | High |
| 3 | Behavior for non-Step callers is unspecified. The spec does not say that `StepContext.tools = None` means lok's default, and sub-task 1 omits `step_context_for_backend` (`src/engine.rs:57-73`). It also does not say how `lok spawn` passes `default` through that helper. | Ollama | High |
| 4 | Evaluation rows are missing for multi-backend `tools` (AC4), the `.lok/local/pre-pr.diff` flow (AC6), the `lok spawn` default (AC9), and reserved-`args` warnings in `get_backends`, synthesis and validation. | Ollama | Medium |
| 5 | The `tools` value grammar is undefined: mixed values such as `["default", "Bash"]`, invalid names, empty strings in the array, and whether lok or the CLI rejects them. | Ollama | Medium |
| 6 | There is a residual read-only exfiltration risk. `Read`, `Grep` and `Glob` can still put the contents of reachable files into a response, and the spec does not acknowledge this. | Ollama | Medium |
| 7 | AC1 says "every `claude` CLI call", which literally includes the `--version` and `--help` calls in `probe_cli` (`src/backend/claude.rs:441-470`). | Ollama | Low |
| 8 | No TOML parse or round-trip test is planned for `Step.tools`, and no test covers `tools` on non-Claude backends. | Ollama | Low |
| 9 | Hooks are correctly out of scope, but the README needs to state that limitation explicitly. | Ollama | Low |
| 10 | The AC numbering is out of order: AC8 and AC9 appear before AC7 (`spec:63-68`). | Ollama | Low |

**Confirmed strengths:** Ollama found the problem statement accurate and the decomposition well-sized. It found no structural conflict with the `Backend` trait, `BackendError` or the cache key design. It also agreed that `--tools` needs `--strict-mcp-config`, and that keeping `args` in user config only matches CLO-632.

## Consolidated Verdict
**NEEDS_REVISION**

The only valid reviewer returned NEEDS_REVISION. The requested changes are clarifications and test coverage, not a redesign.

## Priority Actions
There are no agreement items, so the order is by severity.

1. **Settle the default tool policy (human decision).** Either keep `Read,Grep,Glob` and remove the "Open decision" section, or change AC2 to `--tools ""` and update every workflow and command that depends on reading files.
2. **Extend AC5 to the validation path.** Require the reserved-`args` error to stay visible when `validate.on_error = "pass"`, and add a test for it.
3. **Define non-Step inheritance.** State that `None` means the Claude backend applies lok's default, or add `src/engine.rs` to sub-task 1. In both cases, specify how `lok spawn` passes `default`.
4. **Add the missing evaluation rows** for AC4 multi-backend, AC6, AC9 and warning propagation.
5. **Define the `tools` grammar,** including mixed values, invalid names, empty strings, and which layer rejects them.
6. **Document the read-only exfiltration risk** in the README or a separate security note.
7. **Make the minor fixes:**
   - Limit AC1 to "every Claude query call".
   - Add the `Step.tools` TOML test and a non-Claude backend test.
   - State the hooks limitation in the README.
   - Put the ACs in numerical order.
