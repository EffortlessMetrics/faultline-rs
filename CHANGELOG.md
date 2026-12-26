# Changelog

## Unreleased

### Fixed

- `--shell powershell` keeps the exit code of native commands. Exit 125 was recorded as a failure instead of a skip, which could name the wrong first bad commit.
- `cmd` predicates run as written on Windows. Double quotes were changed before `cmd.exe` saw them.
- `cmd` predicates are refused in a repository on a network path, where `cmd.exe` would run in the Windows directory instead.
- SARIF identifies the version of the exporter independently of the input report schema.
- The shared crates.io README links to the release documentation from every package page.

## 0.1.0 — 2026-12-25

The 0.1.0 candidate adds `faultline-rs queue diagnose` and `queue verify` for
investigating a failed merge group locally. Supply a trusted check and the
failed commit. The report separates a verified reconstruction from a refusal
or a failure to reproduce. The CLI never modifies a queue. Production shadow
activation remains outside this release. See the [worked example](docs/sdlc/merge-queue-recovery.md#try-it-in-a-temporary-repository)
and [release record](https://github.com/EffortlessMetrics/faultline-rs/issues/122).

### Fixed

- Update the locked `rustix` dependency from 1.1.4 to 1.1.6 for [RUSTSEC-2026-0486](https://rustsec.org/advisories/RUSTSEC-2026-0486.html).
- Validate full Git IDs, policy bounds and plan partitions before running queue checks. A stale generation or an unverified failed tree cannot produce a verified recovery, including when verifying a standalone plan (#122).
- Search one boundary per entry for all integration strategies, distinguish different failure signatures and skipped heads, and continue residual diagnosis after an interaction. Recheck contradictory CI evidence, count real retries, and refuse recovery on budget exhaustion (#122).
- Scrub local commands before printing reproduction summaries or scripts and list only artifacts actually rendered. Preserve evidence sources and rejection reasons first encountered in final verification (#122).
- Apply default redaction and Linux noninteractive interruption handling to queue operations. Bind the publication preflight to its receipt and stop when a previously confirmed package disappears (#122).
- Wire the CLI `--force` and `--fresh` flags to `FaultlineApp::localize_with_options` instead of dropping them at dispatch; add end-to-end installed-binary coverage proving warm resume reuses observations while `--force` invalidates and `--fresh` deletes the run and re-probes (#55).
- Spawn Windows probes with `CREATE_SUSPENDED`, assign them to the kill-on-close Job Object before their first instruction, and only then resume their thread, closing the spawn-to-assign containment race (#100). Cap Unix output accumulation at the same 64 KiB per-stream limit as Windows (#101), bound detached reader threads campaign-wide at 32 with an explicit resource error on exhaustion, owner-mark scratch worktrees so concurrent investigation startup cannot reclaim an active checkout, and document execution-deadline vs cleanup-budget timeout semantics (#64).

- Use the full Windows SDK `JOBOBJECT_BASIC_LIMIT_INFORMATION` layout (`PriorityClass`, `SchedulingClass`) with compile-time size/offset assertions, prove native job assignment in a regression test, and exercise the `taskkill` fallback separately instead of letting it mask job-setup failures.
- Keep Unix probe-group lifetime independent of pipe EOF: observe leader exit with `waitid(WNOWAIT)`, signal the owned group unconditionally, then reap, so a descendant that closes both streams cannot keep mutating the checkout.
- Keep the truncation marker when a captured stream is dropped at exactly the cap, retry interrupted reads, drain already-queued stderr at the shared drain deadline, hand unreaped probe children to a late reaper, and require a successful `tasklist` lookup before accepting descendant exit.
- Reserve observation sequence indices before probing and fail with `Domain` on exhaustion instead of wrapping and reordering resume state.
- Parse `\u{...}` and escaped-apostrophe character literals structurally in the scenario scanner so long escapes or `'\''` cannot hide real tests.
- Extend the qualification fixtures with timeout, skip, and deterministic flaky marks, add unruly-probe scenarios, and record the repaired-regression misattribution as a tracked limitation (#103) rather than papering over it.
- Remove all 58 baseline no-panic allowances. The policy gate checks for new debt ([#54](https://github.com/EffortlessMetrics/faultline-rs/issues/54)).
- Update `serde_json` to 1.0.157 for RUSTSEC-2026-0649, RUSTSEC-2026-0650, and RUSTSEC-2026-0659.
- Bound probe output capture, return promptly when a grandchild holds probe pipes open, kill the probe process group on Unix timeout, and close probe stdin.
- Reject zero or excessive `--timeout-seconds`, `--max-probes`, and `--retries` values at the CLI and in `FaultlineApp`.
- Stop reproduction scripts from injecting lines through newlines in invalid env keys.
- Strip the Windows verbatim (`\\?\`) prefix from canonicalized repository roots so `git worktree` operations work on Windows checkouts.
- Return the group leader's verdict promptly on Linux when detached descendants hold probe pipes open (bounded post-exit grace, stragglers terminated) instead of burning the full probe timeout and reporting a timeout for a completed predicate.
- Map invalid-input and clap parse errors to exit code 4 as documented, keeping execution failures at 2.
- Make the scenario atlas ignore test-shaped text inside string literals, remove phantom index entries, and catalogue the real tests.
- Add `faultline-loader` to the crate map, correct stale crate dependencies, and run extended CI on `faultline-rs-v*` tags.
- Bound the probe reader channel and each drain pass, kill the probe process tree on Windows timeouts, validate probe flags before subcommand dispatch, and keep stray execution I/O errors at exit code 2.
- Teach the scenario scanner nested block comments and byte strings, and share the probe bound constants between the CLI and the app layer.
- Contain Windows probe descendants in a kill-on-close Job Object with a bounded `taskkill` fallback, bound every probe kill and wait path (including pipe-capture failures), and share the post-exit drain grace between stdout and stderr in alternating quanta so a held-open pipe cannot starve the other stream.
- Teach the scenario scanner C and raw C string literals, same-line `#[test] fn` and `pub`/`pub(...) fn` declarations, and identifier-prefix guards for prefixed literals; drop the redundant `proptest!` body scan whose only unique matches were false positives on helpers.
- Add an operational qualification suite (`faultline-qual`) with deterministic queue fixtures (`QueueFixtureBuilder`): 20-commit single-regression bisections assert exact attribution, probe budgets, and timing.

### Added

- Read-only GitHub merge-queue adapter and shadow-mode integration: `tools/merge_queue/github_adapter.py` builds versioned manifests from merge-group incidents/events, resolves PR identities and completed check-run evidence through GET-only requests with full identity binding, and runs bounded, deduplicated, cancellable, stale-generation-safe shadow investigations with sanitized probe environment and advisory `authority: none` artifacts. Reference callable workflow `.github/workflows/merge-queue-shadow.yml`; deployment and replay notes in `docs/sdlc/merge-queue-pilot.md`.
- External queue interface: include `faultline-queue` in the `0.1.0` public package set and add `faultline-rs queue diagnose|verify` with versioned JSON Schema contracts (`queue-diagnosis-request` `0.1.0`, `queue-recovery-report` and `queue-recovery-verification` `0.2.0`) generated by `cargo xtask generate-schema`.
- Reproduction fidelity and evidence provenance on queue requests: explicit `expected_failed_commit`, `integration_strategy` (`squash`/`merge`/`rebase`), failure-signature matching, `fidelity`/`reproduction` assessments distinguishing non-reproduction from transience and unverified mechanisms, identity-checked `supplied_observations` reuse with recorded rejected evidence, and expanded accounting/comparison breakdowns (`verification_executions`, reused observations, reconstruction calls, probe duration, wall clock).
- Reference merge-queue diagnosis and recovery controller (`faultline-queue`): per-check prefix localization, isolated reconstructed-change tests, bounded delta debugging for individually-passing interaction subsets, residual diagnosis for multiple independent faults, machine-readable recovery reports, recovery plans, stale-evidence refusal, and verification of reconstructed queues with observation reuse.
- Observable queue integration port and deterministic Git materializer (`QueueIntegrationPort`, `merge-tree`/`commit-tree`) plus real PR-branch `MergeQueueFixtureBuilder` and predicate scripts for qualification.
- Operational qualification for 20-PR recovery scenarios (single bad PR, two independent bad PRs, interaction), repaired regressions, multiple checks, multi-commit PRs, budget exhaustion, conflicting changes, stale evidence, failed recovery, every 20-commit regression position, 50/100-commit queues, build-dependent probes, cold/warm/resume/invalidation, interrupted resumption, concurrency, and Linux cancellation.

- Precise boundary evidence: `BoundaryBasis` now reports `observed_adjacent { unexamined }`, `sampled_no_contradiction { probed, unexamined }`, or `exhaustive`; bounded sampling never implies absence of a violation and exhaustive mode observes every revision (or reports the remaining unexamined count when `max_probes` truncates it). Add explicit `--monotonicity off|sample|sample:N|exhaustive` (with `--verify-monotonicity` kept as the sample alias), validate zero samples, and bump the report contract to `schema_version` `0.4.0`.

- Budgeted monotonicity verification (`--verify-monotonicity`): after the adjacent boundary, probe the tail for a later repair and report a non-monotonic window when one exists. Off by default so the cheap search stays cheap.
- `BoundaryBasis` on `FirstBad` states what the claim rests on (adjacent only, sampled tail, or exhaustive) and is rendered in HTML/Markdown and emitted in `analysis.json`.

### Changed

- Bump the workspace and internal dependency version requirements to `0.1.0`, add a fresh-release `0.1.0` plan (complete public package set, no legacy anchors), and run public API compatibility (`cargo xtask release-compat`) plus release contract tests in pull-request CI so breaking contract changes fail before merge.
- Build `cargo xtask docs-check` output under `target/docs-check/book` (including external SUMMARY side pages) so documentation verification no longer rebuilds tracked `docs/book/` output or dirties the checkout.

## 0.0.1 — 2026-10-14

### Added

- Initial release of `faultline-rs` and 13 supporting crates. The [registry and install record](https://github.com/EffortlessMetrics/faultline-rs/issues/52#issuecomment-7714522819) confirms all 14 packages.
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
- Renamed the public CLI package and executable to `faultline-rs` during qualification and used Cargo-selected test executables to verify the corrected name.
- Published nine fresh packages against five immutable 0.0.1 anchors, with separate source identities and checksum confirmation.

Release tracking: [#52](https://github.com/EffortlessMetrics/faultline-rs/issues/52).
