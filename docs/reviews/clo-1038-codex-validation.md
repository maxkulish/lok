# Pre-PR validation: clo-1038

**Reviewer**: Codex (gpt-5.6-sol)
**Validated**: 2026-12-20
**Pipeline**: lok pre-pr-validation
---

## Verdict: FAIL

The Rust implementation largely matches the design and passes formatting, Clippy, and the full test suite. However, committed HEAD `dcf8999` contains one workflow correctness defect, and AC7 is not satisfied.

Review scope was `main...HEAD`. The current uncommitted workflow/documentation edits were excluded.

## Findings

- **MEDIUM — Pre-PR validation can approve without a usable diff.**  
  At committed HEAD, `.lok/workflows/pre-pr-validation.toml:34-43` creates the diff, but fallback and synthesis use `min_deps_success = 0`, while `write_reports` neither depends on nor validates the diff (`:100-149`, `:211-316`). If `git diff main...HEAD` fails, downstream Claude steps may still run and the workflow can print `GATE OK` without reviewing the branch changes.

- **LOW — The non-Claude multi-backend edge case is untested.**  
  `test_multi_backend_gets_step_tools_but_synthesis_and_validator_get_none` uses two Claude backends. Evaluation row 7a also requires proving that another backend ignores `tools`. The implementation appears correct because only Claude reads the field, but the specified regression test is absent.

## Missing Items

- **AC7 is not satisfied.** The recorded rs-wisper `spec-review` and `pre-pr-validation` runs logged all Claude calls exiting zero, but both finished with the Gemini reviewer failed and reported `SINGLE REVIEWER - NOT CROSS-VALIDATED`. An overall workflow exit code of zero therefore does not meet “finish with both reviewers.”
- No other missing implementation was found for AC1–AC6 or AC8–AC10.

## Recommendations

1. Make diff generation atomic and make `write_reports` fail when the diff step failed or `.lok/local/pre-pr.diff` is missing/empty. The current uncommitted changes appear intended to address this; commit and retest them.
2. Rerun both rs-wisper workflows with real reviewers and retain per-Claude argv and exit-code logs.
3. Add a mock non-Claude multi-backend test proving `tools` has no effect.
4. Re-run `cargo fmt --check`, Clippy, and the full test suite after committing the workflow fix.
