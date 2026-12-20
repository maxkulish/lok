# Pre-PR validation: clo-1038

**Reviewer**: Claude (fallback)
**Validated**: 2026-12-20
**Pipeline**: lok pre-pr-validation
**Note**: The Codex review failed; this is the fallback review
---

## Verdict: PASS_WITH_NOTES

The Rust change matches the spec, and I found no correctness or security defect in it. The main problem is in the `pre-pr-validation` workflow: if its `diff` step fails, the run can still produce a binding verdict.

I only had read-only tools, so I did not run `cargo fmt`, `clippy`, `cargo test` or the real `claude` CLI. I read the committed diff and the working tree, which has uncommitted edits to three files.

**Checked, no problem found:**
- **Tool limits:** every `claude` CLI query goes through `query_cli`, which always passes `--tools` and `--strict-mcp-config`.
- **Forced no-tools:** the validator and the workflow consensus synthesis both override the step's `tools` with an empty list.
- **Config:** both config load paths reject the reserved `args`, and a project `lok.toml` still cannot change `args`.
- **Workflow loading:** file, embedded and `extends` workflows all reach `validate()`, so bad `tools` values fail at load.
- **Bundled workflows:** no `claude` prompt in `examples/workflows/`, `src/workflows/` or the other `.lok/workflows/` files needs `Bash` or `Write`. `design-draft` does, and it now asks for `Write`.

## Findings

### F1 [MEDIUM] A failed `diff` step does not stop the validation gate
**Where:** `.lok/workflows/pre-pr-validation.toml:34-44`, `:107-108`, `:148-149`, `:313-321`; `src/workflow.rs:1775-1784`; `src/main.rs:1244-1261`

**What:** `claude_fallback` and `synthesis` set `min_deps_success = 0`, so they run even when `diff` fails and can give a verdict without seeing the change. In the committed version, `write_reports` can then print `GATE OK`.

The uncommitted edit makes `write_reports` exit 1, but that is not enough. `run_workflow` returns `Ok` when the last step fails, so `lok` exits 0 and both report files already exist. `.pi/orchestrator/phases/implement.md:236` checks only the exit code and those files, so it accepts the run.

**Suggested fix:** Add `test -s .lok/local/pre-pr.diff` to the end of the `diff` step. Then add a guard step with no threshold and no `continue_on_error`:

```toml
[[steps]]
name = "diff_ok"
depends_on = ["diff"]
shell = "true"
```

A hard-failed dependency makes the runner bail (`src/workflow.rs:1807-1813`). `lok` then exits non-zero before any reviewer starts.

### F2 [MEDIUM] Part of the work is not committed
**Where:** `.lok/workflows/pre-pr-validation.toml`, `README.md`, `docs/guides/lok-setup-guide.md`

**What:** The reviewed diff lacks the temp-file write, the empty-diff check, the "read on with offset and limit" prompt text, the `apply_edits` note and the setup guide entry. A PR opened from the current `HEAD` would ship without them.

**Suggested fix:** Commit these edits together with the F1 fix, then regenerate the diff.

### F3 [LOW] A dangling flag in `args` can replace the prompt with `text`
**Where:** `src/backend/claude.rs:297-299`, test at `test_cli_argv_config_args_cannot_swallow_safety_flags_or_prompt`

**What:** With `args = ["--effort"]`, the flag takes `--output-format` as its value. `text` is then left as a positional argument ahead of the real prompt. The safety flags and `--` survive, but Claude may answer the word "text". This follows from how the arguments are ordered; I did not confirm it with the real CLI.

**Suggested fix:** Pass `--output-format=text` as one argument, so a dangling flag consumes all of it. Update the argv order in the spec and the tests to match.

### F4 [LOW] The README overstates two guarantees
**Where:** `README.md:559-561`

**What:**
- "Consensus synthesis always run without tools" is true only for workflow steps. The synthesis calls in `src/tasks/implement.rs:426` and `src/tasks/spec.rs:214` use `run_query`, so they get `Read,Grep,Glob`. AC3 does not cover them.
- "No setting gives lok's `claude` calls MCP tools" has no recorded check against other flags that `args` accepts, such as plugin, settings or browser flags.

**Suggested fix:** Write "consensus synthesis in workflow steps". Either test those flags with `--strict-mcp-config`, or limit the second claim to `--mcp-config` and configured MCP servers.

### F5 [LOW] No test that other backends ignore `tools`
**Where:** `src/workflow.rs`, `test_multi_backend_gets_step_tools_but_synthesis_and_validator_get_none`

**What:** Evaluation row 7a expects `claude` to receive the tools and other backends to ignore them. The test uses `["claude", "claude"]`, so it covers only the first half. Only `claude.rs` reads the field, so this is a coverage gap and not a bug.

**Suggested fix:** Add a mock Codex test that asserts its argv is the same with and without `tools`.

## Missing Items

No acceptance criterion lacks code. These have no recorded evidence in the diff or in `docs/status/clo-1038-workflow.yaml`:

- **AC2:** a real `claude` step told to edit a file leaves `git status --porcelain` unchanged.
- **AC4, row 6:** a real step with `tools = ["Read"]` returns the file content.
- **AC6, row 7e:** a throwaway-clone run writes the diff file. `.lok/local/pre-pr.diff` exists here, which suggests the step works, but no result is recorded.
- **AC7:** both rs-wisper workflows finish with both reviewers, and every `claude` call exits 0. Check the exit codes directly, because `on_error = "pass"` hides failed validator calls.
- **AC8:** `design-draft` writes the design file with the new build.
- **Row 8:** the full pre-merge gate passes.

## Recommendations

1. Fix F1, commit it with the pending edits (F2), and run the pre-merge gate on that commit.
2. Test F1 by making `git diff` fail, for example with a missing base branch. Confirm that `lok` exits non-zero.
3. Record the AC2, AC4, AC6, AC7 and AC8 results in the PR description or the status file.
4. Get a Codex review before merge if possible. The saved synthesis report shows that Codex also failed in the earlier run, with model `no-such-model`, so check whether `CODEX_MODEL` is still overridden.
5. Put two behavior changes in the release notes: `claude` steps are now read-only by default, and `backends.claude.args`, which was ignored before, now takes effect.
6. As a separate follow-up, correct "edition 2024" in the fallback prompt. `Cargo.toml:4` says 2021.
