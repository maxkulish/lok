# Spec: Stop lok's `claude` steps from editing the repository

**Created**: 2026-12-20
**Task**: [CLO-1038](https://linear.app/cloud-ai/issue/CLO-1038/run-lok-claude-steps-without-tools-by-defaul) (High, Bug)
**Estimated scope**: M (about 8 files, 4 sub-tasks)

## 1. Problem Statement

lok runs `claude -p --output-format text [--model M] -- <prompt>` in the user's
worktree (`src/backend/claude.rs`, `query_cli`). Nothing limits tools, so Claude
starts as a full agent with the user's permission settings.

lok uses such calls to validate a reviewer's output and to write combined
reports. Their input is text from another model, which often holds instructions
such as "change this line". During CLO-1035 in rs-wisper, the validator step
applied a suggested fix to `.lok/review-status.sh`, and the next commit picked it
up.

`backends.claude.args` is ignored without a message, so configuration cannot fix
this.

Measured on Claude Code 2.1.353 (`claude -p --output-format stream-json`, the
`init` event):

| Flags | Tools available |
|---|---|
| none | 247, with `Edit`, `Write`, `Bash` |
| `--tools ""` | 217, all MCP tools, with tools that send mail and write files |
| `--tools "" --strict-mcp-config` | 0 |
| `--tools "Read,Grep,Glob" --strict-mcp-config` | `Glob`, `Grep`, `Read` |

So `--tools ""` alone, as the issue proposes, does not close the hole.

Other workflows depend on tools. A scan of the `.lok/workflows` directories under
`~/Code` found `claude` steps whose prompt says to read files (lok, loker and
others) or to run `git diff` (lok, loker and one more). The same applies to `lok ask`, `hunt`, `audit` and `debate`, which
have no step where tools can be requested. A Claude with no tools still answers,
so the loss is silent.

Some steps also write. lok's `.lok/workflows/design-draft.toml` runs a `claude`
step whose prompt says to write the design file with `Write`, and the next step
fails if the file is missing.

## 2. Acceptance Criteria

- [x] AC1: every `claude` CLI query passes `--strict-mcp-config` and `--tools`.
- [x] AC2: without a `tools` field, the value is `Read,Grep,Glob`. A `claude`
      step told to edit a file leaves `git status --porcelain` unchanged. This
      limits Claude's own tools. A step with `apply_edits = true` asks lok to
      write, and lok still does.
- [x] AC3: the `[steps.validate]` call and the multi-backend consensus synthesis
      call pass `--tools ""`, whatever the step asks for.
- [x] AC4: `tools = ["Bash"]` on a step reaches the CLI as `--tools Bash`.
      `tools = []` gives `--tools ""`, and `tools = ["default"]` gives
      `--tools default`. The field also applies in `for_each` iterations,
      multi-backend steps and the `verify` fix retries.
- [x] AC5: `backends.claude.args` are passed to the CLI. `--tools`,
      `--mcp-config`, their `=` forms and `--` are rejected. The message names
      the entry and the step field `tools`. `lok` stops at config load, so no
      caller can hide it. `ClaudeBackend::new` returns the same error to library
      users.
- [x] AC6: lok's own `pre-pr-validation` writes the diff to
      `.lok/local/pre-pr.diff`, and the fallback reviewer and the synthesis step
      read that file, so neither needs `Bash`. A file has no argument size limit.
- [x] AC7: rs-wisper's `spec-review` and `pre-pr-validation` finish with both
      reviewers when run with the new build. Every `claude` call in the run,
      validators and synthesis included, exits 0. A green step is not enough:
      these validators use `on_error = "pass"`, which reports a failed `claude`
      call as a passed validation.
- [x] AC8: lok's `design-draft` `draft` step asks for
      `Read,Grep,Glob,Write` and the workflow still writes the design file.
- [x] AC9: the agent calls of `lok spawn` pass `--tools default`, because their
      job is to build. The planning call keeps lok's default.
- [x] AC10: each `tools` entry is an ASCII alphanumeric name, and `default`
      stands alone. Another value fails the workflow at load. lok passes names
      it does not know to the CLI.

AC7 was run with a substitute model. The second reviewer step in both rs-wisper
workflows selects Gemini, so the throwaway clones ran it with
`ollama-cloud/glm-5.3` through `opencode`. The rest of each workflow was
unchanged. See "Verification results".

**Verification method**: unit tests with a mock `claude` script that records its
argv (AC1, AC3, AC4, AC5); real `claude` runs in a scratch git repository (AC2,
AC4); `lok run` in a throwaway clone of rs-wisper (AC7).

## 3. Constraints

**Must**:
- Keep `--` directly before the prompt.
- Order the argv `-p --tools T --strict-mcp-config [args] --output-format text
  [--model M] -- prompt`. A dangling flag in `args` then cannot swallow the
  safety flags or `--`, and a step's model wins over one in `args`.
- Fail when the installed `claude` does not know a flag. Do not retry without it.
- Keep `args` user-config only (CLO-632).

**Must-not**:
- Do not restrict tools by prompt text.
- Do not edit workflows in other repositories in this change.
- Do not change the codex, gemini, ollama or bedrock backends, or Claude API mode
  (it has no tools).

**Prefer**:
- A typed `StepContext` field over the untyped `options` map. The library has
  never been published from this repository (`docs/lessons/clo-660-l1.md`).

**Escalate when**:
- A real run shows that `Read,Grep,Glob` can change a file or reach a network
  service.

## 4. Decomposition

1. **Carry the field**: `StepContext.tools: Option<&[String]>` (`None` = lok's
   default) and `Step.tools: Option<Vec<String>>`. Set it in `step_context`
   (single-backend and `for_each` steps), in the context that the multi-backend
   branch of `src/workflow.rs` builds for each backend (it does not call
   `step_context`), and in `WorkflowEditRequester` (fix retries). Force
   `Some(&[])` in validation and in consensus synthesis, which calls
   `step_context` and so must override the step's field. `None` means the Claude backend applies lok's
   default, so `step_context_for_backend` needs no change. `spawn` sets the
   `tools` field of the context that helper returns. Files:
   `src/backend/context.rs`, `src/workflow.rs`, `src/spawn.rs`,
   `src/backend/retry.rs` (tests).
2. **Build the argv**: add `args` to `ClaudeMode::Cli`, reject the reserved
   entries in `new` and at config load, pass the flags in `query_cli`. Files:
   `src/backend/claude.rs`, `src/config.rs`.
3. **Fix lok's own workflows**: AC6 and AC8. Files:
   `.lok/workflows/pre-pr-validation.toml`, `.lok/workflows/design-draft.toml`.
4. **Document**: the default, the `tools` field and the `args` rule. A tool being
   available does not grant permission to use it, hooks still run, and an older
   lok ignores `tools` without a message. Files: `README.md`.

**Dependency order**: 1 before 2; 3 and 4 are independent.

## 5. Evaluation

| # | Test | Expected Result | How to Run |
|---|------|-----------------|------------|
| 1 | argv with no `tools` | `--tools Read,Grep,Glob --strict-mcp-config` | `cargo test claude` |
| 2 | argv for validate and consensus synthesis | `--tools ""` | `cargo test` |
| 3 | argv with `tools = ["Bash"]`, `[]`, `["default"]` | `Bash`, empty, `default` | `cargo test` |
| 4 | `args` with `--tools`, `--mcp-config` or `--` | error that names the entry | `cargo test claude` |
| 4a | dangling flag in `args`, no model | `--output-format` follows it, `--` stays before the prompt | `cargo test claude` |
| 4b | argv in a `for_each` iteration and a fix retry | the step's `tools` | `cargo test` |
| 5 | step told to edit a file, real CLI | `git status --porcelain` unchanged | scratch repo, `lok run` |
| 6 | step with `tools = ["Read"]`, real CLI | file content in the step output | scratch repo, `lok run` |
| 6a | `design-draft`, new build | the design file exists | throwaway clone |
| 7 | rs-wisper workflows, new build | both reviewers finish; every `claude` call exits 0 | throwaway clone, a `claude` wrapper on `PATH` that logs argv and exit code |
| 7a | multi-backend step with `tools` | `claude` gets them, other backends ignore them | `cargo test` |
| 7b | `spawn` agent call and planning call | `default`, and lok's default | `cargo test` |
| 7c | `tools` parsed from TOML; invalid and mixed values | parsed; load error | `cargo test` |
| 7d | a `codex` backend beside `claude` in a step with `tools` | `codex` argv has no `--tools`; `claude` gets the list | `cargo test` |
| 7d | reserved `args` in the user config | `lok` exits with the message | `cargo test` |
| 7e | `pre-pr-validation` diff step | `.lok/local/pre-pr.diff` holds the diff | throwaway clone |
| 8 | full gate | pass | `cargo fmt --check && cargo clippy -- -D warnings && cargo test` |

**Edge cases to verify**:
- A step that sets `tools` with a non-Claude backend: the field has no effect.
- A prompt that starts with `-` stays a prompt.

## Verification results (2026-12-20, Claude Code 2.1.353)

| Check | Result |
|---|---|
| Cargo gate, and the `bedrock`, no-default-features and docs builds | pass |
| Real `claude` told to edit a file and create one (AC2) | tools were `Read`, `Glob`, `Grep`; `git status --porcelain` empty; the validator ran with `--tools ""` |
| `tools = ["Read"]` and `["Bash"]`, real `claude` (AC4) | file content in the output |
| lok `pre-pr-validation` with Codex forced to fail (AC6) | fallback and synthesis read `.lok/local/pre-pr.diff`; all `claude` calls exit 0 |
| `design-draft` (AC8) | design file written with `--tools Read,Grep,Glob,Write` |
| `diff` step in a repository without `main` | `lok` exits 1 before any reviewer starts |
| rs-wisper `spec-review` and `pre-pr-validation` (AC7) | both finish with Codex and `glm-5.3` reporting OK; `pre-pr-validation` reviewed a diff of 9 files and 1,512 inserted lines; 6 `claude` calls (3 per workflow) exit 0, no `error_passthrough` |

## Effects and follow-ups

- Steps elsewhere that run `git diff` themselves (`implement-gate` in loker and
  one other repository) or write a file (`design-draft` in loker and two other
  repositories) need a `tools` line. Follow-up.
- lok's `claude` calls have no MCP tools, and no setting restores them.
- With read tools, a prompt injection can still put the content of a readable
  file into the answer. The README states this.
- Hooks from settings files are out of scope. They are the user's own code.
- The fix reaches other repositories only after a release and an upgrade of the
  installed lok.

## Decision: the default tool set

The issue says no tools by default. On 2026-12-20 Max chose `Read,Grep,Glob`
instead, because existing workflows, `ask`, `hunt`, `audit` and `debate` read
files, and a Claude with no tools answers without them and gives no error. The
accepted cost is the disclosure risk in "Effects and follow-ups".
