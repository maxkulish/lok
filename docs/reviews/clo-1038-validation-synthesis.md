# Pre-PR validation: clo-1038

**Reviewer**: Synthesis (Claude)
**Validated**: 2026-12-20
**Pipeline**: lok pre-pr-validation
---

## Reviewer Status
| Reviewer | Status | Detail |
|----------|--------|--------|
| Codex | OK | Full report with verdict FAIL: 1 MEDIUM, 1 LOW, and AC7 unmet. It reviewed committed HEAD `dcf8999` and reports that formatting, Clippy and the full test suite pass. The workflow marked the step `success=False`, but the report is complete, so I used it. The input does not show why the step was marked failed. |
| Claude fallback | OK | PASS_WITH_NOTES: 2 MEDIUM, 3 LOW. It had read-only tools and ran no tests. It also read the uncommitted edits. |

I checked the findings against the spec, the diff and the working tree with read-only tools. I ran no commands or tests.

## Verdict
PASS_WITH_NOTES

Codex's FAIL is not carried over. Its one correctness defect is a small workflow fix, and its AC7 objection concerns a reviewer that this change does not touch. Neither is a design divergence.

## Must Fix Before PR
- **M1 [MEDIUM]: a failed `diff` step does not fail the gate** (Codex finding 1, fallback F1). Confirmed.
  - **Cause:** `claude_fallback` and `synthesis` set `min_deps_success = 0`, and a met threshold skips the hard-failure check (`src/workflow.rs:1775-1784`). They can therefore give a verdict without seeing the change. At HEAD, `write_reports` can then print `GATE OK`.
  - **The uncommitted fix is not enough:** it makes `write_reports` exit 1, but `run` returns `Ok` after a failed last step (`src/workflow.rs:2851`). `run_workflow` does not check step results either (`src/main.rs:1244-1261`), so `lok` exits 0. The orchestrator checks only the exit code and the report files (`.pi/orchestrator/phases/implement.md:236`).
  - **Fix:**
    - End the `diff` step with `test -s .lok/local/pre-pr.diff`.
    - Add a step `diff_ok` with `depends_on = ["diff"]` and `shell = "true"`, without `min_deps_success` or `continue_on_error`.
    - The runner then bails while it prepares that depth (`src/workflow.rs:1807-1813`), before any reviewer starts, and `lok` exits non-zero.
  - **Check:** make `git diff` fail once, and confirm the non-zero exit.
- **M2 [MEDIUM]: part of the work is not committed** (fallback F2). The edits to `.lok/workflows/pre-pr-validation.toml`, `README.md` and `docs/guides/lok-setup-guide.md` are missing from the reviewed diff. Commit them with M1.
- **M3 [LOW]: the README makes a false safety statement** (fallback F4, first part). `README.md:559` says that consensus synthesis always runs without tools. That holds only for workflow steps. The synthesis calls in `src/tasks/spec.rs:214` and `src/tasks/implement.rs:426` use `run_query`, so they get `Read,Grep,Glob`. Write "consensus synthesis in workflow steps".
- **M4: record the real-run checks that the spec requires** (fallback "Missing Items"). This is missing evidence, not a known defect. Put the results in the PR description or the status file:
  - **AC2:** a real `claude` step told to edit a file leaves `git status --porcelain` unchanged.
  - **AC4, row 6:** a real step with `tools = ["Read"]` returns the file content.
  - **AC6, row 7e:** the `diff` step writes the diff file in a throwaway clone.
  - **AC7, exit-code part:** the logged exit code of every `claude` call in the rs-wisper runs. Codex reports that all were zero.
  - **AC8:** `design-draft` writes the design file with the new build.
  - **Row 8:** the full cargo gate passes on the final commit.

## Out of Scope / Deferred
- **AC7, "both reviewers finish"** (Codex "Missing Items"). Codex reports that the Gemini reviewer failed in both rs-wisper runs. I found no record of those runs in this repository, so I could not confirm it.
  - The criterion is unmet as written, so do not tick it. State the result in the PR.
  - It does not block, because this change does not touch the Gemini backend.
  - Max can later amend the criterion or ask for a rerun with a working second reviewer.
- **No test that a non-Claude backend ignores `tools`** (Codex finding 2, fallback F5). Row 7a expects one. Only `src/backend/claude.rs:287` reads the context field, so this is a coverage gap and not a bug.
- **A dangling flag in `args` can leave `text` as a positional argument** (fallback F3). This needs a malformed user config. The current order is the one that the spec requires, and the safety flags and `--` survive. `--output-format=text` is a reasonable follow-up.
- **"No setting gives lok's `claude` calls MCP tools"** (fallback F4, second part). Nobody has recorded a test of plugin, settings or browser flags in `args`. `args` come from the user config only, which limits the exposure.
- **`lok` exits 0 when the last step of a workflow fails.** This existed before the change. It also weakens the other `GATE FAIL` checks in `write_reports`, so it needs its own task.
- **Release notes:** say that `claude` steps are now read-only by default, and that `backends.claude.args` now takes effect.
- **Wrong edition in the fallback prompt:** it says 2024, but `Cargo.toml:4` says 2021. This existed before the change.

## False Positives / Tooling Artifacts
- **Codex recommendation 1 is incomplete.** Making `write_reports` fail does not make `lok` exit non-zero. Use the guard step in M1.
- **The fallback's note that Codex failed with `no-such-model` is out of date.** It describes the earlier saved report. Codex produced a full review in this run, so the request for a Codex review is met.
- **The `success=False` mark on Codex** does not mean that the review is missing or unusable.

## Recommendation
PROCEED_WITH_FIXES. The Rust change matches the spec, and neither reviewer found a correctness or security defect in its tool restriction. Use one bounded iteration: add the `test -s` check and the `diff_ok` guard step, correct the README sentence, and commit these with the pending edits. Then confirm that a failed `git diff` makes `lok` exit non-zero, run `cargo fmt --check && cargo clippy -- -D warnings && cargo test` on that commit, and record the M4 results. State in the PR that the "both reviewers" part of AC7 is unmet. Stop and ask the user if the guard step does not produce a non-zero exit, if any `claude` call in the rs-wisper runs exited non-zero, or if a real run shows that `Read,Grep,Glob` can change a file or reach a network service.
