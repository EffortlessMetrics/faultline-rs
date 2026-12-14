# Operational qualification matrix

Faultline's release gates qualify it as a Rust package. This matrix qualifies
it as an operated tool: what has actually been demonstrated against
merge-queue-shaped workloads, on which platforms, and what remains open.

Status vocabulary (a scenario advances only when its evidence does):

- **planned** — scenario named, no executable test yet.
- **implemented** — test exists and passes on the authoring platform.
- **locally qualified** — passes on Windows and Linux (WSL) against live
  probes, and the harness proves the intended probes actually executed.
- **reviewed** — independent review round completed with findings resolved.
- **integrated** — merged to `main`.

"Qualified" never means "works on every topology"; each row states the
topology it covers and its known limits.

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
| Multiple independent regressions | — | planned (#106) | — | Prefix search finds the first; it does not enumerate all faults |
| Interacting regressions (two passing changes fail together) | — | planned (#106) | — | Needs isolated/subset testing, not prefix search |
| Overlapping / dependent regressions | — | planned (#106) | — | — |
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
| Cancellation and interruption | planned (#107) | — | `run_cancellable` exists; no qualification scenario yet |
| Resumption / observation reuse | planned (#107) | — | Unit coverage exists; no queue-level scenario |
| Concurrent investigations | planned (#107) | — | Per-probe groups exist; no contention scenario |
| Resource budget enforcement | planned (#107) | — | Unix output accumulation is still uncapped (#101) |
| Escaped descendants (`setsid`) | documented limitation | `docs/follow-up-issues.md` §2 | Needs cgroup v2 or a PID namespace |

## Git and merge-queue topology

| Scenario | Status | Notes |
|----------|--------|-------|
| Linear 20-commit queue | integrated | Above |
| Multi-commit PRs / attribution to PR identity | planned | Reports commit hashes today |
| Merge commits | planned | `git_repo_builder_merge` covers fixture construction only |
| Squash / rebase queue strategies | planned | — |
| Synthetic merge-queue heads | planned | — |
| Queue composition changing during recovery | planned | — |
| Reference merge-queue recovery loop | planned (#108) | Baseline → enqueue → fail → diagnose → isolate → reverify → proceed |

## Scale and economics

| Scenario | Status | Notes |
|----------|--------|-------|
| 20 changes | integrated | Asserted below naive sequential and near binary ideal |
| 50 / 100 / larger | planned (#107) | — |
| Cheap vs build-dependent probes | planned | — |
| Cold vs warm execution | planned | — |
| Sequential vs parallel probes | planned | No parallel probe execution today |
| Naive-sequential and `git bisect` comparison | planned | Baseline helpers exist (`naive_sequential_probes`, `ideal_binary_probes`) |

## How to reproduce

Windows (PowerShell) and Linux (WSL), from the repository root:

```powershell
cargo test -p faultline-qual
cargo test -p faultline-probe-exec
cargo test -p faultline-fixtures
```

The harness counts actual `ProbePort::run` calls, so a scenario that stops
producing real executions (the earlier vacuous 0.25 s "pass") fails its
budget assertions instead of passing silently.
