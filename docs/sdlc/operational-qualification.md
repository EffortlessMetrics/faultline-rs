# Operational qualification matrix

Faultline's release gates qualify it as a Rust package. This matrix qualifies
it as an operated tool: what has actually been demonstrated against
merge-queue-shaped workloads, on which platforms, and what remains open.

Status vocabulary (a scenario advances only when its evidence does):

- **planned** — scenario named, no executable test yet.
- **implemented** — test exists and passes on the authoring platform.
- **verified** — passes on Windows and Linux (WSL) against live probes, and
  the harness proves the intended probes actually executed.
- **reviewed** — independent review round completed with findings resolved.
- **integrated** — merged to `main`.

"Qualified" never means "works on every topology"; each row states the
topology it covers and its known limits.

## 0.1.0 release checks

The [release record](https://github.com/EffortlessMetrics/faultline-rs/issues/122)
tracks exact revisions, platforms, archives and registry evidence. Historical
platform results below do not establish a new build's platform coverage.

On 2026-12-25, Rust 1.93.1 ran the six-package matrix against candidate
[`82d1bdf`](https://github.com/EffortlessMetrics/faultline-rs/commit/82d1bdfe017ac7a342d9904b654ae40ab3ba92d1).
[Native Windows](https://github.com/EffortlessMetrics/faultline-rs/actions/runs/51796278384/job/160128942359)
passed 191 tests and [Linux under WSL2](https://github.com/EffortlessMetrics/faultline-rs/actions/runs/51796278384/job/160128941937)
passed 196. Each platform skipped one fixture documentation example.
The SIGINT test runs only on Linux.

| Scenario | Status | Test or entry point | Evidence required |
|----------|--------|---------------------|-------------------|
| Ordered prefix and residual attribution | verified | `queue_contract.rs`, `queue_recovery.rs` | One boundary per PR under all three strategies. A different failure cannot implicate an earlier PR. |
| Uncertain, conflicting or exhausted evidence | verified | `queue_contract.rs` | Skipped head remains incomplete. Conflicting CI results require a fresh check. Each retry consumes the global budget. |
| Refusal and stale plan | verified | `queue_cli.rs`, [two-entry example](merge-queue-recovery.md#try-it-in-a-temporary-repository) | A verified reconstruction exits 0. A stale generation or failed fidelity exits 1. Invalid schemas or partitions exit 4 before checks. |
| Report redaction | verified | `queue_cli.rs`, `loading_e2e.rs` | Environment and output opt-outs are independent. |
| Linux cancellation | verified on WSL2 | `interrupt.rs` | Noninteractive SIGINT exits 130 and leaves no probe or linked checkout. |
| Exact install | release gate | [Registry verification](../../RELEASE.md#verify-the-published-cli) | Match 15 checksums, install the exact version outside the checkout and repeat positive and negative controls. |

## Diagnostic correctness

| Scenario | Topology | Status | Evidence | Limits / notes |
|----------|----------|--------|----------|----------------|
| Single persistent regression, head (1) | 20 commits, linear | integrated | `faultline-qual/tests/single_regression.rs::single_regression_at_head` | Exact `FirstBad`, high confidence |
| Single persistent regression, middle (7) | 20 commits, linear | integrated | `single_regression_mid_queue` | — |
| Single persistent regression, operator example (14) | 20 commits, linear | integrated | `single_regression_at_fourteen` | — |
| Single persistent regression, tail (19) | 20 commits, linear | integrated | `single_regression_at_tail` | Transition is the last edge |
| Unusable declared bad boundary | Repaired queue, head passes | integrated | `non_monotonic.rs::repaired_queue_head_passes_is_rejected` | Rejected as `InvalidBoundary`, exit 4 |
| Regression repaired later (interior repair), default search | 20 commits, one repair | integrated (documented default) | `non_monotonic.rs::interior_repair_is_misattributed_by_adjacent_search`; `evidence_basis.rs::default_search_reports_observed_adjacent_with_unexamined_revisions` | Default search stays cheap and states the pair is observed with `unexamined` revisions; it does not claim persistence beyond the pair |
| Regression repaired later, bounded sampling | 20 commits, one repair | integrated | `non_monotonic.rs::verification_finds_the_interior_repair` | `sample` / `Sample(8)` reports `SuspectWindow` + `NonMonotonicEvidence` when it finds the repair; without one it reports `SampledNoContradiction` with unexamined count and does not prove absence (`evidence_basis.rs::sample_verification_without_contradiction_reports_unexamined_revisions`) |
| Regression repaired later, exhaustive verification | 20 commits, one repair | integrated | `evidence_basis.rs::exhaustive_verification_detects_an_interior_repair` | Probes every revision in the sequence; reports observed non-monotonic behavior |
| Exhaustive verification of a persistent regression | 20 commits, no repair | integrated | `evidence_basis.rs::exhaustive_verification_observes_every_revision` | `BoundaryBasis::Exhaustive`; all 20 revisions observed exactly once; excludes unexamined intervals for this predicate, not arbitrary interactions |
| Exhaustive verification truncated by budget | 20 commits, `max_probes=8` | integrated | `evidence_basis.rs::exhaustive_budget_exhaustion_is_not_reported_as_exhaustive` | Reports `SampledNoContradiction` with remaining `unexamined` revisions; never claims exhaustive |
| Zero monotonicity sample rejected | Mock ports | integrated | `faultline-app::tests::monotonicity_sample_zero_is_rejected_before_probing` | Invalid input before any probe |
| Monotonicity CLI mode parsing | CLI parser | integrated | `faultline-rs::tests::monotonicity_mode_parser_accepts_off_sample_and_exhaustive` | `off`, `sample`, `sample:N`, `exhaustive`; invalid values rejected |
| Non-monotonic reporting contract | Synthetic observations | integrated | `non_monotonic.rs::observing_a_repair_forces_a_non_monotonic_window` | Reporting contract; the opt-in tail search produces this window |
| Untestable revision at the boundary (timeout) | 20 commits, hanging transition | integrated | `unruly_probes.rs::timeout_at_boundary_yields_indeterminate_window` | `SuspectWindow` + `IndeterminateRevision` |
| Untestable revision at the boundary (skip) | 20 commits, exit 125 transition | integrated | `unruly_probes.rs::skip_at_boundary_yields_skipped_window` | `SuspectWindow` + `SkippedRevision` |
| Flaky interior commit with retries | 20 commits, deterministic [fail, pass, pass] | integrated | `unruly_probes.rs::flaky_interior_keeps_monotonic_verdict_with_degraded_confidence` | Majority verdict stands; confidence degrades to medium |
| Anomaly below an observed boundary | Anomaly at 10, clean boundary later | characterized | `unruly_probes.rs` comments | Not reported unless exhaustive verification observes it; the default search treats it as unexamined |
| Observed non-monotonic behavior | Fail below a pass | integrated | `non_monotonic.rs::observing_a_repair_forces_a_non_monotonic_window` | `SuspectWindow` / `Inconclusive` carries `NonMonotonicEvidence`; low confidence when a window is reported |
| Unresolved interval with skipped/indeterminate observations | Unusable revision in window | integrated | `unruly_probes.rs::timeout_at_boundary_yields_indeterminate_window`, `skip_at_boundary_yields_skipped_window` | `SuspectWindow` with `SkippedRevision`/`IndeterminateRevision`; never attributed as a clean boundary |
| Multiple independent regressions | 20 PRs, two fail markers | integrated (#106, #108) | `queue_recovery.rs::two_independent_bad_prs_are_both_isolated_and_recovered` | Both PRs isolated by reconstructed-change tests; 14 predicate executions with 7 cache reuses vs 20 naive sequential; recovered queue verified |
| Interacting regressions (two passing changes fail together) | 20 PRs, two gate files | integrated (#106, #108) | `queue_recovery.rs::interaction_between_individually_passing_prs_is_identified` | Bounded delta debugging finds the 2-entry minimal subset (20 predicate executions, 20 subset experiments max); both members pass individually; no member blamed independently; recovered queue verified |
| Overlapping / dependent regressions | Conflicting PR edits / multi-check multi-commit | integrated (#106) | `queue_recovery.rs::budget_exhaustion_and_unapplicable_change_stay_honest`, `multiple_checks_and_multi_commit_prs_are_diagnosed_and_verified` | Conflicting changes return `UnapplicableChange` and refuse a plan; two checks and a multi-commit PR are attributed per check |
| Incorrectly supplied good boundary | — | planned | — | Only the bad-boundary rejection is covered today |
| Flaky endpoints (endpoint probe times out under load) | — | observed | this campaign | A short probe deadline against a loaded host turns a healthy endpoint into `Indeterminate` and rejects the run; policy for endpoint retries is undefined |

## Execution correctness

| Scenario | Status | Evidence | Limits / notes |
|----------|--------|----------|----------------|
| Timeout containment, Windows | integrated | `probe_taskkill_fallback_contains_timeout_tree`, `probe_kills_descendant_tree_on_timeout` | Job Object kills the tree; fallback covers timeouts only |
| Native Windows Job Object assignment | integrated | `probe_establishes_native_job_containment` | Child spawns `CREATE_SUSPENDED`, is assigned to the kill-on-close job, and only then resumes; falls back to bounded `taskkill` only when job setup fails |
| Descendant outliving a normal exit, Windows | integrated | `probe_job_contains_descendant_after_normal_exit` | Kill-on-close |
| Descendant closing both pipes, Linux | integrated | `unix.rs::descendant_with_closed_pipes_cannot_outlive_probe` | Group lifetime tracked separately from pipe EOF; the group signal is best-effort, so a member outside the privilege boundary can survive while the leader's verdict stands |
| Drain deadline marks output incomplete | integrated | `drain_remaining_preserves_queued_stderr_when_stdout_held_open` | A stream still held open at the grace deadline is marked truncated rather than presented as complete |
| PID reuse during cleanup | integrated | `unix.rs::leader_terminated` (waitid/WNOWAIT) | Leader stays a zombie until the group signal is sent |
| Unreaped children at the kill deadline | integrated | `unix.rs::incomplete_shutdown_transfers_child_to_reaper`; `reap_in_background` | Late exit is reaped by a detached waiter |
| Truncation marker at the exact cap | integrated | `preview_marks_dropped_output_even_at_exact_cap` | — |
| Cancellation and interruption | integrated (Linux, #107) | `scale_economics.rs::cancellation_stops_a_running_probe_promptly`; resumption after simulated interruption qualified cross-platform |
| Resumption / observation reuse | integrated (#107) | `scale_economics.rs::cold_warm_resume_and_forced_invalidation_reuse_observations`, `interrupted_investigation_resumes_from_cached_observations`; queue findings report `cache_reuses` |
| Concurrent investigations | integrated (#107) | `scale_economics.rs::concurrent_investigations_against_the_same_repo_do_not_interfere`; scratch worktree owner markers prevent cross-run cleanup |
| Resource budget enforcement | integrated (#101, #107, #115) | `preview_marks_dropped_output_even_at_exact_cap`, `reader_thread_budget_rejects_excess_and_releases_slots`, `unix.rs::pipe_accumulation_is_capped_and_marks_dropped` | Unix and Windows cap each stream at 64 KiB with a dropped marker; detached reader threads are bounded campaign-wide at 32 with an explicit resource error and RAII slot release |
| Escaped descendants (`setsid`) | documented limitation | `docs/follow-up-issues.md` §2 | Needs cgroup v2 or a PID namespace |

## Git and merge-queue topology

| Scenario | Status | Notes |
|----------|--------|-------|
| Linear 20-commit queue | integrated | Above |
| Multi-commit PRs / attribution to PR identity | integrated (#107, #108) | `queue_recovery.rs::multiple_checks_and_multi_commit_prs_are_diagnosed_and_verified`; queue artifact maps synthetic states to PR entry ids |
| Merge commits | integrated (#118) | `faultline-git::merge_queue_integration_tests::integration_strategies_share_trees_but_preserve_topology`: synthetic `merge` states create two-parent commits with the expected tree |
| Squash / rebase queue strategies | integrated (#118) | `integration_strategies_share_trees_but_preserve_topology`: squash single-parent and rebase multi-commit linear replay share the reconstructed tree; tree equality does not prove history-sensitive check equivalence |
| Synthetic merge-queue heads | integrated (#108) | `GitAdapter` implements `QueueIntegrationPort` via deterministic `merge-tree` + `commit-tree` cumulative states |
| Queue composition changing during recovery | integrated (#108) | `queue_recovery.rs::stale_evidence_and_unverified_policy_refuse_recovery` returns `StaleEvidence` when the fingerprint changes |
| Reference merge-queue recovery loop | integrated (#108) | `queue_recovery.rs::single_bad_pr_recovers_with_verified_reconstructed_queue`, `two_independent_bad_prs_are_both_isolated_and_recovered`, `interaction_between_individually_passing_prs_is_identified`: diagnosis artifact + recovery plan + verified reconstructed queue; 8 predicate executions (single bad PR), 14 (two bad PRs) vs 20 naive sequential |
| Externally callable queue CLI and versioned contracts | integrated (#118) | `queue_cli.rs::queue_cli_diagnoses_verifies_and_detects_stale_generation`, `queue_cli_rejects_unsupported_manifest_version_as_invalid_input`; JSON Schemas `queue-diagnosis-request` `0.1.0`, `queue-recovery-report`/`queue-recovery-verification` `0.2.0` | `queue diagnose` / `queue verify`; stale generation exits `1` without acting |
| Reproduction fidelity and failure-mechanism equivalence | integrated (#118) | `queue_contract.rs::fidelity_mismatch_and_missing_expected_commit_refuse_attribution`, `not_reproduced_is_distinct_from_transient_or_recovered`, `mismatched_failure_signature_is_mechanism_unverified`, `tree_equivalent_failed_merge_group_commit_is_recognized_without_claiming_commit_equality` | Tree fidelity against actual failed commit, `not_reproduced` distinct from transient, signature mismatch refused |
| Supplied evidence identity and invalidation | integrated (#118) | `queue_contract.rs::supplied_observations_reuse_after_identity_validation_and_invalidation` | Repository/env/check/tree/commit mismatches rejected and recorded; accepted endpoints reduce executions |
| Merge/squash/rebase queue representations | integrated (#118) | `faultline-git::merge_queue_integration_tests::integration_strategies_share_trees_but_preserve_topology` | Trees equivalent; merge commits keep two parents; rebase keeps multi-commit PR linear history |
| Historical failed merge-group replay | integrated (cargo-allow, Linux WSL native copy, #119) | `docs/sdlc/merge-queue-pilot.md`; artifacts `docs/examples/merge-queue-replay-cargo-allow-*.report.json` | Real run `43440661101` reproduced, isolated `pr-4784`, verified recovered queue in 2 probes / ~6.3 s; real run `43530218125` correctly refused on already-bad baseline in 1 probe / ~2.7 s |
| GitHub adapter and shadow-mode pilot component | integrated (#119) | `tools/merge_queue/tests/test_github_adapter.py`; `.github/workflows/merge-queue-shadow.yml` | Read-only GET adapter, identity-bound check-run collection, bounded subprocess timeout, lock/cache dedupe, sanitized env, stale-generation refusal, shadow report with `authority: none` |
| CLI resume / `--force` / `--fresh` modes | integrated (#120) | `faultline-rs::cli_modes::cli_resume_force_and_fresh_control_probe_execution` | Installed-binary end-to-end run proves warm resume executes 0 new probes, `--force` invalidates and re-probes, `--fresh` deletes/re-probes while preserving sibling run state and unrelated repo files |

## Scale and economics

| Scenario | Status | Notes |
|----------|--------|-------|
| 20 changes | integrated; every position 1..19 locally qualified (#107) | Asserted below naive sequential and near binary ideal; all 19 interior transitions verified in `scale_economics.rs::every_regression_position_in_twenty_commit_queue_localizes_exactly` |
| 50 / 100 / larger | integrated (#107) | 50 changes: 7 executions (ideal 8, naive 50); 100 changes: 9 executions (ideal 9, naive 100), `scale_economics.rs::fifty_and_hundred_commit_queues_stay_near_binary_ideal`; elapsed metrics exclude fixture construction |
| Cheap vs build-dependent probes | integrated (#107) | Real `cargo check --offline` probe localized a compile failure in 5 executions / ~12.4 s wall clock (`scale_economics.rs::build_dependent_probe_localizes_a_compile_failure`) |
| Cold vs warm execution | integrated (#107) | Cold run probes; warm run reuses every cached observation with 0 predicate executions; `--force` invalidates and re-probes (`cold_warm_resume_and_forced_invalidation_reuse_observations`) |
| Sequential vs parallel probes | not implemented | Probes run sequentially within an investigation; concurrent investigations are qualified (`concurrent_investigations_against_the_same_repo_do_not_interfere`) |
| Naive-sequential and `git bisect` comparison | integrated (#107) | Single-fault counts compare with `ideal_binary_probes` and `naive_sequential_probes`; queue recovery reports predicate executions, cache reuses, checkouts, integration calls, subset experiments and wall clock. Ordinary bisection equals Faultline on one persistent regression; Faultline adds causal attribution, multi-fault continuation and interaction subset search |

## How to reproduce

Windows (PowerShell) and Linux (WSL), from the repository root:

```powershell
cargo test --locked -p faultline-qual -p faultline-queue -p faultline-git
cargo test --locked -p faultline-probe-exec -p faultline-fixtures -p faultline-rs
```

The harness counts actual `ProbePort::run` calls, so a scenario that stops
producing real executions (the earlier vacuous 0.25 s "pass") fails its
budget assertions instead of passing silently.
