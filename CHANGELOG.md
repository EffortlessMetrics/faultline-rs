# Changelog

## 0.1.0 — Unreleased

### Breaking changes

Command line:

- Localization now rejects a good-to-bad range that is not a single parent chain, for example one that contains a merged branch, and exits with code 4 before probing. 0.0.1 put such commits in one line and could report a wrong boundary. Use `--first-parent` with a good revision on that chain; a good revision off the chain is also rejected ([#97](https://github.com/EffortlessMetrics/faultline-rs/pull/97)).
- Localization needs Git 2.33 or later.
- Invalid arguments and other invalid input exit with code 4. In 0.0.1 most of them exited with code 2, which now means only an execution error.
- `--timeout-seconds` must be between 1 and 86400, `--max-probes` at least 1 and `--retries` at most 10. Other values are rejected.
- On Windows, probes get an empty standard input instead of inheriting the caller's. Linux and macOS probes still inherit it.
- Predicates and Faultline's own Git commands no longer inherit variables that bind Git to the caller's repository, such as `GIT_DIR` and `GIT_INDEX_FILE`. Variables passed with `--env` still apply.
- The repository's post-checkout hook does not run in probe checkouts. Put any setup it did into the predicate.
- A reproduction script with redacted environment values or a scrubbed secret refuses to run (exit 125, with a message) instead of running the predicate with the text `[REDACTED]`. Supply redacted values through the environment.
- Runs cached by 0.0.1 are not reused, so the first 0.1.0 run of an investigation probes again.

Reports:

- `analysis.json` uses `schema_version` `0.4.0`. A `FirstBad` outcome has a new `basis` field and the search policy has a new `monotonicity` field. Reports written by 0.0.1 still load.

Rust API:

- `faultline-types`: `SearchPolicy` gains the public field `monotonicity`, `LocalizationOutcome::FirstBad` gains `basis`, and `FaultlineError` gains the variants `Integration` and `BudgetExhausted`. Struct literals, patterns without `..` and exhaustive matches must be updated.
- `faultline-git`: `GitAdapter::codeowners_for_paths` returns an empty map when there is no CODEOWNERS file, as the port contract states, instead of mapping every path to `None`.

### Added

- Merge-queue diagnosis: `faultline-rs queue diagnose` reads a JSON manifest with the baseline, ordered entries, checks and failed merge-group commit, and writes a diagnosis and recovery report. `faultline-rs queue verify` checks a recovery plan again and refuses stale evidence. Neither changes a queue or merges a pull request. Queue commands need Git 2.38 or later, or 2.40 for the `rebase` strategy ([#99](https://github.com/EffortlessMetrics/faultline-rs/pull/99), [#116](https://github.com/EffortlessMetrics/faultline-rs/pull/116), [#118](https://github.com/EffortlessMetrics/faultline-rs/pull/118)).
  - Each check is localized over the reconstructed queue, and a suspect change is tested alone. Changes that fail only together are found with a bounded subset search. Diagnosis continues after each finding, so independent faults on the same check are all reported.
  - The `squash`, `merge` and `rebase` strategies are supported. Attribution requires the rebuilt queue to have the same tree as `expected_failed_commit`. Setting `require_reproduction_fidelity` to `false` allows an exploratory diagnosis when that commit is not supplied, but the recovery plan is then refused.
  - `expected_failure_signature` applies to every failure used for attribution. A change that fails in another way, or a deciding state that was skipped, timed out or did not apply, is reported as unresolved and nothing is quarantined.
  - A change is blamed only if adding it broke the queue, alone or together with earlier changes. When a change may fail only because one it is stacked on was left out of a test, the finding is unresolved and nothing is quarantined. Exceptions: a change stacked on one that breaks the check by itself, or on every member of a failing combination, is reported as a second failing change, and a change that breaks the queue and also fails alone is reported as failing by itself even if it only needs an earlier change. Pass/fail results do not separate these cases; a declared `expected_failure_signature` can.
  - An empty or blank `expected_failure_signature` is rejected with exit code 4. It would match every failure.
  - A baseline check that is skipped or times out makes the diagnosis inconclusive (exit code 3) and is not reported as a failing baseline.
  - `unapplicable_change` is reported only for real merge conflicts and names the files. A missing commit or an unsupported Git version is an error.
  - Earlier CI results can be supplied as evidence and are reused only when all identity fields match. Contradictory results for the same state are rejected and the check is run.
  - The manifest is rejected with exit code 4 if `flake_policy.retries` is above 0, or if `base`, an entry head or `expected_failed_commit` is not a full commit id.
  - A report is written even when the probe budget runs out during verification, the kept queue cannot be rebuilt or a change cannot be applied alone. Inconclusive diagnoses exit with code 3.
  - Reports redact check environment values and scrub secrets by default. `--unsafe-include-env` and `--unsafe-include-output` turn this off. An explicit `--repo`, including `--repo .`, overrides the manifest's `repo_root`.
- The `faultline-queue` crate, which contains the queue controller, and JSON Schemas for the queue request (`0.1.0`), recovery report and verification artifact (both `0.2.0`).
- A read-only GitHub adapter for merge queues, `tools/merge_queue/github_adapter.py`, in the repository but not in the published crates. It builds manifests from incident files and `merge_group` payloads, can collect completed check runs as evidence (this requires `--environment-fingerprint`), and runs advisory shadow diagnoses without passing GitHub tokens and common credential variables to investigated code. The workflow `.github/workflows/merge-queue-shadow.yml` serves only this repository as shipped ([#119](https://github.com/EffortlessMetrics/faultline-rs/pull/119)).
- `--monotonicity off|sample|sample:N|exhaustive` looks for later repairs that contradict the reported boundary. `--verify-monotonicity` is short for `--monotonicity sample`, which uses at most 8 sampling probes. The default is `off`. `N` limits only the sampling probes: after a contradiction, narrowing resumes within `--max-probes` and the result is a non-monotonic window, unless that budget runs out ([#105](https://github.com/EffortlessMetrics/faultline-rs/pull/105), [#114](https://github.com/EffortlessMetrics/faultline-rs/pull/114)).
- `BoundaryBasis` on `FirstBad` states what the claim rests on: `observed_adjacent`, `sampled_no_contradiction` or `exhaustive`, with the number of revisions not examined. It appears in the JSON, HTML and Markdown reports.
- A warning when a probed commit has submodules, because probe checkouts do not populate them.
- Library additions: `HistoryPort::resolved_repo_root` with a default implementation, `QueueIntegrationPort`, `ExecProbeAdapter::with_cancellation` and `run_cancellable`, `faultline_types::redact_probe_spec`, `REPLAY_REFUSED_EXIT_CODE`, `MAX_PROBE_RETRIES` and `MAX_PROBE_TIMEOUT_SECONDS`.
- Repository: a private qualification suite, `faultline-qual`, for bisection and queue scenarios.

### Changed

- All workspace packages move to `0.1.0`. The release publishes 15 crates from one commit.
- On Linux with non-terminal standard input, each probe runs in its own process group. A timeout stops the whole group. SIGINT, SIGTERM and SIGHUP (a closed terminal or dropped SSH session) also stop it, no result artifact is written, and Faultline exits with 130, 143 or 129. Under `nohup`, SIGHUP stays ignored.
- When Faultline runs from a Linux terminal, and on macOS and other Unix systems, a timeout still stops only the direct child process. Processes it started can keep running.
- Probe checkouts contain the whole commit even if your own checkout is sparse. In a partial clone this can fetch missing files.
- On Windows, `cmd` predicates in a network (UNC) checkout are refused. Previously cmd.exe ran them in the Windows directory.
- Repository: pull-request CI checks public API compatibility and the release contract. CI Extended (mutation testing) runs only when started manually; release tags still get the supply-chain checks.
- Repository: `cargo xtask docs-check` builds the book under `target/` and no longer changes tracked files.

### Fixed

Secrets:

- Shareable reports scrub real Stripe keys (`sk_live_`, `sk_test_`, `rk_live_`, `rk_test_`). 0.0.1 matched only a spelling Stripe does not issue.
- Scrubbing also covers changed paths and the change-surface summary.
- `reproduce` applies the redaction policy to `--program`/`--arg` predicates and to its text summary. `--unsafe-include-output` shows raw commands.
- `.faultline/runs/`, which holds unredacted environment values and output, contains its own `.gitignore`, so `git add` does not pick it up.

Localization:

- `--force` and `--fresh` work. 0.0.1 accepted them and did nothing ([#55](https://github.com/EffortlessMetrics/faultline-rs/issues/55)).
- Rerunning a command after a branch or `HEAD~N` moves no longer fails with "not part of the revision sequence". Cached results outside the current range are ignored and kept.
- With `--retries`, the reported exit code, output and timeout come from an attempt that has the reported class.
- A rejected boundary states the exit code, signal or timeout, and says when the result was cached and that `--force` probes again.
- Annotated tags and revision expressions such as `:/message` resolve to commits, and `--repo` may name a subdirectory ([#97](https://github.com/EffortlessMetrics/faultline-rs/pull/97)).
- The run lock excludes a second live process on Windows as well as Unix, including during `--fresh`. A run that fails or is killed no longer leaves a lock that can block later runs. When a run is locked, the error names the owning process and lock file.

Probes and checkouts:

- Large probe output no longer blocks the predicate until it times out; output is read while the probe runs ([#57](https://github.com/EffortlessMetrics/faultline-rs/pull/57)). Each captured stream keeps at most 64 KiB and is marked when truncated.
- A finished predicate is recorded promptly when a background process it started still holds its output open. A timeout in that situation is recorded as indeterminate. A run that accumulates more than 32 blocked output readers stops with an error ([#101](https://github.com/EffortlessMetrics/faultline-rs/issues/101)).
- On Windows, probes run in a Job Object, so a timeout also stops the processes they started. If the job cannot be set up, Faultline falls back to `taskkill` ([#100](https://github.com/EffortlessMetrics/faultline-rs/issues/100)).
- On Windows, `--cmd` predicates that contain double quotes reach cmd.exe unchanged. Previously a different command ran.
- `--shell powershell` predicates keep the exit code of a failed native command. Previously every failure became 1, so exit code 125 (skip) was recorded as a failure and could lead to the wrong first-bad commit.
- Windows checkouts work when the repository path resolves to the `\\?\` form, which `git worktree` rejects.
- Running Faultline from a commit hook can no longer overwrite your index.
- A second Faultline process no longer deletes the checkout of a running probe. Checkouts left by crashed runs are removed after about 25 hours, and a failed checkout no longer leaves a worktree behind.

Suspect surface:

- File names with non-ASCII or special characters are reported as they are, not in Git's quoted form, so their classification and owner are correct.
- CODEOWNERS directory rules without a trailing slash, such as `/crates/payments`, apply to the files below them.
- Owner hints fall back to the most frequent author of the last 90 days when the repository has no CODEOWNERS file. Ties are broken by name.
- That fallback reads the history once, however many files changed, so a regression in a very large commit does not delay the report.
- Only files named exactly `build.rs` are classified as build scripts, so `src/rebuild.rs` is ranked as ordinary source.

Reports, exports and reproduction:

- The HTML report's Exit column shows plain exit codes instead of `Some(0)` or `None`.
- The Markdown dossier labels the number of searched revisions as the search range instead of `Window width`, and says when its suspect table shows only the first 10 entries.
- `--unsafe-include-env` applies to the reproduction script in the Markdown dossier, and `--no-render --markdown` writes the `dossier.md` it reports.
- `diff-runs` reports the outcome as changed only when the outcome type or boundary commits differ.
- The SARIF export percent-encodes file paths as valid URI references and reports the Faultline version as the tool version.
- The JUnit export stays well-formed XML when a path contains `]]>` or an author name contains control characters.
- `reproduce --commit` accepts an unambiguous abbreviated SHA of at least 4 characters. An ambiguous one is rejected with exit code 4.
- `reproduce --shell` for several commits runs every commit and prints each exit status, instead of stopping at the first failing predicate.
- The combined script can be piped into a shell even when the predicate reads standard input. The predicate can no longer consume the remaining commits.
- Reproduction scripts change into the absolute repository root, run `cmd` and PowerShell predicates with the recorded shell instead of `sh -c`, and refuse to run when that shell is missing or a cmd predicate cannot be passed to it unchanged.
- Reproduction scripts run in Git Bash on Windows no longer let it rewrite recorded arguments and environment values that look like POSIX paths, such as `/C` or `BASE=/api`.
- Reproduction scripts keep a PowerShell predicate's native exit code, as probes do, so a commit recorded as skipped (125) no longer replays as a failure (1).
- Predicates in reproduction scripts get empty standard input, so they cannot wait for input or consume a script that is piped into a shell.
- Environment keys that contain a newline can no longer add lines to a reproduction script.

Dependencies and repository:

- Update `serde_json` to 1.0.157 for RUSTSEC-2026-0649, RUSTSEC-2026-0650 and RUSTSEC-2026-0659.
- Retire all 58 no-panic allowances. `check-no-panic-family` passes with an empty allowlist ([#94](https://github.com/EffortlessMetrics/faultline-rs/pull/94)).
- Release Check does not cache unpacked registry sources or workspace build output, so package verification always compiles the current commit. It compares registry checksums only on publishing runs, and its time limit is 120 minutes.
- `cargo xtask ci-full` runs the test suite once, with snapshot detection, and on Windows tests xtask in a separate target directory.
- `cargo xtask mutants` applies `mutants.toml`. `mutants` and `scaffold scenario` accept the documented `--crate` flag (previously `--crate-name`). `cargo xtask fuzz` can start again.
- The scenario atlas scanner ignores test-like text inside string literals and comments, recognizes same-line and `pub` test declarations, and no longer accepts index entries for tests that do not exist.

### Removed

- Links to probe log files in the HTML report. The files were never in the report directory. The report names the streams that were truncated at the capture limit instead.

### Known limitations

- Probes run under `<repo>/.faultline/scratch`, so tools that search parent directories can read files from your current checkout. The [predicate contract](docs/book/src/reference/predicate-contract.md) describes a workaround.
- On Linux, a process that leaves the probe's process group, for example through `setsid`, is not stopped on a timeout.
- CI runs on Linux only.

## 0.0.1 — 2026-10-14

### Added

- Initial crates.io release of the `faultline-rs` command-line package and its 13 supporting library crates.
- Package descriptions, repository/readme metadata and inherited Rust 1.93 requirements.
- Registry version requirements for internal runtime dependencies and a documented publication order.

### Fixed

- Upgrade quick-xml, anyhow and rand to the minimum patched versions for the advisories found by the release security scan.
- Repair three documentation links and update cargo-deny configuration for the installed checker.

- Restore the complete declared Apache-2.0 license and include it in all runtime package archives.
- Version the six public runtime-crate development dependencies; keep private fixtures unpublished.

### Changed

- Align the workspace package version to the initial release target, 0.0.1.
- Keep `xtask` and `faultline-fixtures` unpublished.
- Apply user-approved policy settings for unicode-ident =1.0.24 and local development/private paths.
- Renew only the 58 existing no-panic allowances through 2026-11-14; track cleanup in [#54](https://github.com/EffortlessMetrics/faultline-rs/issues/54).
- Lead the README and first-run guide with the user's problem, use path, evidence and limits.
- Rename the public CLI package and executable from `faultline-cli` to `faultline-rs`, including help text, diagnostic prefixes and installation guidance. The supporting library package names and report schema contracts are unchanged.
- Use Cargo-selected integration-test executables so a stale `faultline-cli` binary cannot satisfy naming qualification.
- Publish in two parts: five crates from the original source, then the remaining nine, qualified against them, from the corrected source.

Release tracking: [#52](https://github.com/EffortlessMetrics/faultline-rs/issues/52).
