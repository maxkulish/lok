# Spec Review: clo-1038

**Reviewer**: Claude (fallback)
**Reviewed**: 2026-12-20
**Pipeline**: lok spec-review
**Note**: The external reviewer failed; this is the fallback review

---

# Specification review: CLO-1038 (fallback reviewer)

I checked the spec against the code in this worktree, the installed `claude` 2.1.353 and the rs-wisper workflows. I ran no model calls, so the table of tool counts and the behavior of real edits are taken from the spec.

## 1. Problem Statement

The problem is real and well described.

- `query_cli` passes no tool flags (`src/backend/claude.rs:255-269`).
- `ClaudeBackend::new` drops `config.args` in CLI mode without a message (`src/backend/claude.rs:80-88`).
- The finding that `--tools ""` leaves MCP tools available is important, and it justifies `--strict-mcp-config`.

**Gap: the scan of affected workflows is incomplete.** It lists steps that read files or run `git diff`, but no step that writes files. One of those is in this repository:

- `.lok/workflows/design-draft.toml:61` runs a `claude` step.
- Its prompt says "Write the file directly via the Write tool" (`.lok/prompts/design-draft-prompt.md:60`).
- The next step fails with `GATE FAIL` if the file is missing.
- `.pi/orchestrator/phases/design.md:106` runs this workflow, so the new default breaks lok's own design phase.
- Two other repositories have the same prompt. loker also has a `design-draft.toml`, but I did not check its prompt.

## 2. Acceptance Criteria

| AC | Assessment |
|---|---|
| AC1 | Clear and testable. |
| AC2 | Testable. It departs from the issue, see section 5. |
| AC3 | Correct for `--tools`, but `--mcp-config` in `args` gives MCP tools back to the validator. The spec admits this only under "Effects". |
| AC4 | `--tools` makes a tool available but does not grant permission. "Can run a shell command" therefore depends on the user's permission settings, and the test can pass on one machine and fail on another. |
| AC5 | Incomplete. Some callers hide the rejection, see below. |
| AC6 | Covers only `pre-pr-validation`, and has a size risk, see section 5. |
| AC7 | Achievable. The rs-wisper validation and synthesis prompts receive their input as text and need no tools. |

**AC5, hidden errors.** Rejecting bad `args` in `new` does not always stop the run:

- `get_backends` prints a warning and continues without Claude (`src/engine.rs:274`).
- Consensus synthesis prints "Couldn't create synthesis backend, using first response" and drops the reason (`src/workflow.rs`, synthesis branch).
- Validation passes the error to the `on_error` policy. lok and rs-wisper both set `on_error = "pass"`.

The same paths weaken the constraint "Fail when the installed `claude` does not know a flag".

**Missing criterion:** lok's other workflows that use `claude` must still finish, `design-draft` in particular.

## 3. Constraints & Assumptions

**The argument order does not protect the `--` separator.** The spec puts `--tools` before `args` so that a dangling flag cannot swallow it. A dangling flag can still swallow `--` when no model is set. I confirmed this with the real CLI:

```
claude -p --tools "" --strict-mcp-config --output-format text --append-system-prompt -- --version
→ 2.1.353 (Claude Code)
```

`--append-system-prompt` consumed `--`, and the CLI then read the prompt as a flag. This breaks the spec's own edge case, "A prompt that starts with `-` stays a prompt". To fix it, put a flag that is always present, such as `--output-format text`, between `args` and `--`. That also stops `args` from changing the output format.

Other points:

- The typed `StepContext` field is the right choice and matches `sandbox` and `apply_edits`.
- `BackendKey` contains the whole `BackendConfig`, so different `args` already get separate backend instances.
- `Step` does not use `deny_unknown_fields`. An older lok therefore ignores `tools` without a message and runs the step with full tools. Add this to the README text.

## 4. Decomposition / Phases

The order is sound and the size is realistic. Changes needed:

- **Sub-task 1:** name the call sites.
  - `step_context` covers normal, `for_each` and multi-backend steps.
  - `WorkflowEditRequester` needs its own field for the fix retries.
  - Consensus synthesis also calls `step_context` (`src/workflow.rs:2307`), so it inherits the step's tools unless it is overridden.
- **Sub-task 3:** add `tools` to the `draft` step in `.lok/workflows/design-draft.toml`. It needs `Write` plus the read tools.
- **Evaluation:** add these tests:
  - a dangling flag in `args` with no model set
  - `tools` in a `for_each` iteration and in a fix retry, which AC4 promises but the table does not name
  - a `design-draft` run

## 5. Risks & Open Questions

1. **A large diff can exceed the argument limit (high).** AC6 puts the diff into the prompt, and lok passes the prompt as one process argument.
   - On this Mac, a 1,000,000-byte argument worked and a 1,100,000-byte argument failed with "Argument list too long".
   - Linux normally limits one argument to 128 KiB.
   - Two of the last 12 merges on `main` have diffs of 149 KB and 412 KB, so both would fail on Linux.
   - rs-wisper already hit this error on CLO-900, as a comment in its `pre-pr-validation.toml` records.
   - The spec must choose a solution: send the prompt through stdin, write the diff to an ignored file that Claude reads, or set a size limit with a visible truncation marker.
2. **Default tools (decision for Max).** I recommend the spec's `Read,Grep,Glob`. The fallback reviewers in `spec-review` and `design-review` must read files, and `ask`, `hunt`, `audit` and `debate` have no place to request tools. The issue says "without tools by default", so this needs explicit approval.
3. **Hooks are not covered (low).** `--tools` does not disable hooks from settings files, so a hook can still change the worktree. State this as out of scope, or check it in the AC2 test.
4. **`lok spawn` loses write access (medium).** The spec records this, but users get no way to restore it, because `args` rejects `--tools` and `spawn` has no step field. Confirm that this is intended.

## Verdict

NEEDS_REVISION

The approach is correct. The revision is small, but the spec as written breaks lok's own `design-draft` workflow and adds a size failure to `pre-pr-validation`.

## Priority Actions

1. **High:** add `.lok/workflows/design-draft.toml` to the scope with a `tools` line that includes `Write`, and add an acceptance criterion for it. List loker and the two other repositories as follow-ups.
2. **High:** define how AC6 passes a large diff without exceeding the argument limit.
3. **High:** get Max's decision on the `Read,Grep,Glob` default, then move it from "Open decision" into the criteria.
4. **Medium:** fix the argument order so that a dangling flag in `args` cannot swallow `--`, and test it without a model.
5. **Medium:** state what the user sees when `args` is rejected or a flag is unknown in `get_backends`, consensus synthesis, and validation with `on_error = "pass"`.
6. **Medium:** decide whether `--mcp-config` in `args` may reach the AC3 calls. If not, omit `args` there or reject that flag.
7. **Medium:** confirm the loss of write access in `lok spawn`.
8. **Low:** make the AC4 test independent of personal permission settings, and add the missing `for_each` and fix-retry tests.
9. **Low:** document that older lok versions ignore `tools`, and that hooks still run.
