# Release-Hardening Follow-Up Issues

Accepted release-hardening candidate: `b5c784e`
(`fix(release): harden probe lifecycle, scanner, and release gates`).

Final-tree qualification at acceptance (all exit 0): `cargo fmt --check`,
`cargo xtask ci-fast`, `cargo xtask ci-full`, `cargo xtask release-check`,
`cargo xtask smoke`, `cargo test -p xtask --test scenarios`; plus the
`faultline-probe-exec` suite executed on Windows and on Linux (WSL).
See the session close-out for the full gate table.

The items below are preserved as distinct follow-ups. None of them reopens
the release-hardening campaign; each is scoped to be worked (or explicitly
declined) on its own evidence.

## 1. Spawn-to-Job-Object assignment race (Windows containment gap)

`JobGuard::assign` runs immediately after `spawn`, but a child that spawns a
grandchild *and exits* inside that window leaves the grandchild outside the
job. Closing the window requires suspended native process creation
(`CREATE_SUSPENDED` + manual thread resumption), i.e. reimplementing process
creation instead of `std::process::Command`. Evaluate whether the residual
risk justifies that complexity.

## 2. Unix `setsid` escape (containment limitation)

The Unix kill path signals the child's process group; a descendant that
calls `setsid`/`setpgid` escapes it (documented at `kill_child_tree`).
Assess against the supported probe contract: predicates that double-fork
out of their group are currently outside it.

## 3. Detached reader-thread accumulation

Reader threads are detached by design (see `spawn_stream_reader`): at most
two linger per probe run, normally unblocked promptly by job/group kill.
But that is a per-probe bound, not a run-wide bound — a long campaign whose
probes repeatedly escape detached descendants could accumulate threads and
pipe handles. Track thread/handle pressure across many-probe runs before it
matters at scale; this is the follow-up most likely to bite as campaign
sizes grow.

## 4. Probe timeout semantics (execution deadline vs cleanup time)

`run()` returns the timeout observation after kill, bounded reap
(`POST_KILL_WAIT`), and bounded drain (`READER_GRACE`), all past the probe
deadline; `duration_ms` includes that cleanup tail. Decide and document
whether the probe timeout is purely the execution deadline with cleanup
accounted separately, and whether any caller depends on the distinction.

## 5. Platform lifecycle asymmetry (normal-exit descendants)

On Windows, kill-on-close reaps descendants that outlive even a
normally-exiting probe; on Unix those are left alone (documented at
`kill_child_tree`). Determine whether normally-exiting probes should leave
descendants alive on either platform, and converge the contract if not.

## 6. Tracked generated documentation gets mutated by verification

`cargo xtask docs-check` rebuilds the committed mdbook output under
`docs/book/` (and side pages) as part of checking links, dirtying the
checkout; the committed book was already stale relative to its sources
before that. Fix `docs-check` so verification does not mutate the
checkout (build the book elsewhere), and schedule a separate book-refresh
chore if the tracked output is meant to stay in sync.

## 7. Panic-allowlist burn-down (renewal is not remediation)

`policy/no-panic-allowlist.toml` was renewed through 2027-03-31 with 748
findings receipted and 0 unallowlisted. Renewal preserves the gate; it does
not reduce the debt. Keep the existing burn-down work (issue #54) open and
continue shrinking the receipted count toward elimination.

## Next campaign: operational qualification

The release gates qualify faultline as a Rust package. The next campaign
should qualify it as an operated tool: diagnosing large merge queues (20+
PRs), multiple/interacting regressions, flake-vs-regression
discrimination, attribution quality with reproducible evidence, and probe /
checkout / CI-compute economics feeding automated merge-queue recovery.
