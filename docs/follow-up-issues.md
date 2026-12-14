# Release-Hardening Follow-Up Issues

Accepted release-hardening candidate: `b5c784e`
(`fix(release): harden probe lifecycle, scanner, and release gates`).

Final-tree qualification at acceptance (all exit 0): `cargo fmt --check`,
`cargo xtask ci-fast`, `cargo xtask ci-full`, `cargo xtask release-check`,
`cargo xtask smoke`, `cargo test -p xtask --test scenarios`; plus the
`faultline-probe-exec` suite executed on Windows and on Linux (WSL).
See the session close-out for the full gate table.

## Disposition (integration round, PR #99)

- Item 1 (spawn race) -> issue #100; reassessed after the job-layout fix:
  containment now actually engages, so only the spawn-to-assign window
  remains (closing it needs suspended creation); #100 kept open with that
  scope.
- Item 2 (setsid escape) -> comment on #59 (inside its boundary).
- Item 3 (reader accumulation) -> issue #101.
- Item 4 (timeout semantics) -> comment on #64 (probe-budget scope).
- Item 5 (asymmetry) -> narrowed by the Linux post-exit verdict change;
  remainder in the #59 comment.
- Item 6 (tracked docs) -> issue #102.
- Item 7 (panic burn-down) -> verified complete against the zero-entry
  allowlist; #43 closed with evidence.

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

## 5. Platform lifecycle asymmetry (narrowed, verify the remainder)

Both platforms now reap stragglers on every path and report the group
leader's verdict. Linux never treats pipe EOF as proof that the owned
group exited: once the leader is seen to have terminated (observed with
`waitid(WNOWAIT)` so the PID stays reserved), the group is signalled
unconditionally and only then is the leader reaped. Windows assigns a
kill-on-close job with the full SDK layout and proves assignment in a
test. The remaining asymmetries are ordering/timing details (close-time
vs post-signal reaping, 2 s vs 1 s drain caps) and the macOS/other-Unix
fallback, which only signals the direct child. Decide whether those
differences need converging, and qualify the fallback path if macOS
becomes a supported platform.

Known residual on Linux: a descendant that escapes the process group via
`setsid`/`setpgid` cannot be reached by a group signal. Bounding that would
need cgroup v2 or a PID namespace; document it as an explicit limitation
rather than implying total containment.

## 6. Tracked generated documentation gets mutated by verification

`cargo xtask docs-check` rebuilds the committed mdbook output under
`docs/book/` (and side pages) as part of checking links, dirtying the
checkout; the committed book was already stale relative to its sources
before that. Fix `docs-check` so verification does not mutate the
checkout (build the book elsewhere), and schedule a separate book-refresh
chore if the tracked output is meant to stay in sync.

## 7. Panic-allowlist burn-down — superseded upstream

Upstream burned the allowlist to zero entries (PR #94 plus the burn-down;
`check-no-panic-family` now passes with no receipts). The renewal recorded
in the release-hardening campaign was dropped in favor of the upstream
retirement during integration. Remaining action: verify issue #43 (burn down
83 baseline entries) can be closed against the zero-entry allowlist, and
keep any new panic-family findings receipt-free by fixing them fallibly at
introduction time.

## 8. Repaired regressions: evidence basis and budgeted verification

`LocalizationSession::next_probe` stops at the first adjacent pass/fail
pair, so a regression repaired later in the queue is never observed by the
default search. Two changes address the honesty gap (#103):

- `FirstBad` now carries `BoundaryBasis` (`adjacent_observed`,
  `tail_sampled { probed }`, or `exhaustive`), rendered in HTML/Markdown
  and emitted in `analysis.json`; the schema change is additive and
  serde-defaulted.
- `SearchPolicy.monotonicity` (`off` by default, `sample(n)`,
  `exhaustive`) drives a bounded tail search; `--verify-monotonicity`
  selects `sample(8)`. Finding a pass flips the result to `SuspectWindow`
  with `NonMonotonicEvidence` at low confidence.

Residual: default runs still stop at the observed boundary (now stated
explicitly), `sample(n)` can miss a repair outside its half-way points,
and only `exhaustive` rules one out within `max_probes`. Whether queue
controllers should default verification on is a cost/product decision.
Multiple independent faults and interaction testing remain separate
problems (#106). Merged in #105.

## Next campaign: operational qualification

The release gates qualify faultline as a Rust package. The next campaign
should qualify it as an operated tool: diagnosing large merge queues (20+
PRs), multiple/interacting regressions, flake-vs-regression
discrimination, attribution quality with reproducible evidence, and probe /
checkout / CI-compute economics feeding automated merge-queue recovery.
