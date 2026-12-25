# Merge-queue diagnosis and recovery integration

The `faultline-queue` crate is the supported controller that turns Faultline's
diagnostic evidence into queue diagnosis, a proposed recovery plan, and
verification of a reconstructed queue. It is part of the `0.1.0` public package
set and exposed through the `faultline-rs` CLI; it is also exercised directly
against real Git fixture repositories by `faultline-qual`.

It keeps **diagnostic authority separate from queue mutation authority**: it
never mutates an external queue, merges a PR, or retags a commit.

## External interface

```bash
faultline-rs queue diagnose \
  --manifest queue-manifest.json \
  --output recovery-report.json

faultline-rs queue verify \
  --manifest queue-manifest.json \
  --plan recovery-report.json \
  --output verification.json
```

- `queue diagnose` runs diagnosis, proposes a `RecoveryPlan`, and (when the
  plan is `Proposed`) reconstructs and verifies the kept queue. It writes a
  `RecoveryReport` JSON artifact.
- `queue verify` accepts a standalone `RecoveryPlan` JSON or a
  `RecoveryReport` containing a `plan`, validates evidence freshness, and writes
  a versioned `RecoveryVerificationArtifact`. It validates the manifest in the
  same way as `queue diagnose`. A changed queue composition,
  checks, policy, strategy, expected failed commit, generation, environment, or
  supplied evidence fingerprint yields `stale_evidence` and a non-zero exit.
- `--repo` before the subcommand overrides the manifest `repo_root` when needed.
- Exit codes: `0` verified recovery / verified plan; `1` refused, failed, stale,
  or not recovered; `3` no action / inconclusive / not reproduced; `2` execution
  error; `4` invalid manifest, plan, or arguments. The JSON artifact is written
  for every completed investigation, including non-zero outcomes.
- On Linux with non-terminal stdin, SIGINT, SIGTERM or SIGHUP stops the running
  check, writes no artifact, and exits `130`, `143` or `129`. Under `nohup`,
  SIGHUP stays ignored.
- Recovery reports redact check environment values and scrub secret-like text by
  default, so the `checks` in a report cannot be reused as manifest input. The
  report's plan can still be verified against the original manifest. The global
  flags `--unsafe-include-env` and `--unsafe-include-output`, given before
  `queue`, keep the raw values. The manifest itself is your file and is not
  redacted.

### Contracts and schemas

- `schemas/queue-diagnosis-request.schema.json` — manifest contract
  (`schema_version` `0.1.0`) containing `base`, ordered `entries`, named
  `checks`, `policy`, `expected_failed_commit`, `integration_strategy`,
  `repository_identity`, `environment_fingerprint`, `queue_generation`, and
  optional `supplied_observations`.
- `schemas/queue-recovery-report.schema.json` — diagnosis + plan + verification
  + outcome + accounting + comparison (`schema_version` `0.2.0`).
- `schemas/queue-recovery-verification.schema.json` — standalone verification
  artifact (`schema_version` `0.2.0`).

`cargo xtask generate-schema` regenerates all three queue schemas together with
`analysis-report.schema.json`; CI checks for drift. This is an additive/
breaking contract bump from the earlier private report: queue report
`schema_version` is the compatibility boundary, and manifests with an
unsupported version are rejected with exit code `4`.

## Inputs and reconstruction

A manifest supplies the known-good baseline commit, ordered `QueueEntry` values
(PR identity + head commit), named checks (`ProbeSpec` + optional
`expected_failure_signature`), policy, and—for authoritative attribution—the
actual failed merge-group/queue commit `expected_failed_commit`.

- `base`, every entry `head`, and `expected_failed_commit` must be full 40- or
  64-character commit ids. A branch or tag name could move without making the
  plan stale.
- `expected_failure_signature` must not be empty or blank, because it would match
  every failure. Omit it when no mechanism is declared.
- `policy.search.flake_policy.retries` must be `0`, because each check runs once
  per queue state.
- Every queued commit and its history must be present in the local repository.

A manifest that breaks either of the first two rules is rejected with exit code
`4` before any check runs. Queue commands need Git 2.38 or later, and Git 2.40 or
later for the `rebase` strategy. A missing commit or an unsupported Git version
stops the command with a Git error (exit `2`); it is not reported as
`unapplicable_change`, which is reserved for real merge conflicts.

`QueueIntegrationPort::integrate_with_strategy` materializes cumulative states
without mutating the caller's checked-out branch. The Git adapter supports:

- `squash` (default): one single-parent cumulative commit per entry;
- `merge`: cumulative two-parent merge commits;
- `rebase`: replays each PR commit linearly, keeping multi-commit PRs
  multi-commit.

Materialization is deterministic (`git merge-tree --write-tree` +
`commit-tree` with fixed metadata), so the same baseline/entry subset produces
the same commit and observations can be reused by content identity.

### Reproduction fidelity

Before spending probes, diagnosis resolves the reconstructed full-queue tree
and the `expected_failed_commit` tree. Fidelity is `verified` only when the
trees match under the declared strategy. A tree mismatch yields
`fidelity_mismatch`; an expected commit that is not supplied or cannot be read
yields `fidelity_unverified`. Both stop before attribution and refuse recovery.
Setting `require_reproduction_fidelity: false` (the default is `true`) permits
exploratory diagnosis when no expected commit is supplied, but a recovery plan
is still refused unless fidelity is verified.

Tree equality proves tree-content fidelity for the reconstructed strategy; it
does **not** prove that history-sensitive checks observe identical commit
topology or identical CI environment inputs. Those remain explicit limits
below.

### Failure reproduction versus transience

`diagnosis.reproduction` distinguishes:

- `reproduced { failing_checks, mechanism_verified }` — the reconstructed head
  failed. `mechanism_verified` is true only when every failing check declared an
  `expected_failure_signature` and the observed output (or supplied evidence)
  matched it.
- `not_reproduced { observed_checks, reasons }` — fidelity was verified but all
  supplied checks passed on the reconstructed head. This is inability to
  reproduce; it does **not** prove the original failure was transient (it may
  depend on environment, predicate version, or CI-only inputs).
- `mechanism_unverified` — the check failed but the expected failure signature
  did not match, so a different mechanism cannot be treated as the same failure.
- `fidelity_not_established` / `baseline_not_good` / `incomplete` — explicit
  stopping reasons. `baseline_not_good` means a check failed on the baseline.
  `incomplete` also covers a baseline or queue head check that was skipped or
  timed out.

## Evidence reuse and cost accounting

`supplied_observations` lets an adapter pass prior CI observations. Reuse
requires matching all material identity fields: repository, commit, tree,
check id + check-definition fingerprint (including probe script/env/timeout),
environment fingerprint, and—for failing observations with an expected
signature—failure signature. Mismatches are recorded in
`diagnosis.rejected_evidence` and counted; they are never silently accepted.
When records that pass the identity checks disagree about one queue state, all of
them are rejected and the check runs.

A supplied observation for the actual `expected_failed_commit` may be reused for
the reconstructed full-queue head only when fidelity is verified by tree
equality; the record explicitly marks equivalence as
`tree_equivalent_expected_head` rather than pretending commit identity is
equal. Other commits require exact commit + tree identity.

`QueueAccounting` separates:

- `predicate_executions` (all new probe runs) and the part of them spent on
  verification, `verification_executions`. `prefix_search_executions` is always
  `0` in `0.1.0`: probes run by the prefix search are counted only in
  `predicate_executions`;
- `reused_observations` (supplied CI evidence accepted) and
  `rejected_supplied_observations`;
- `cache_reuses` (in-investigation observation cache);
- `integration_calls` (queue reconstruction/subset states), `checkouts`,
  `subset_experiments`, `search_runs`, and `total_probe_duration_ms`.

`BaselineComparison` ships naive-sequential and ideal-binary probe counts
alongside actual executions, verification executions, cache reuses,
supplied-observation reuses, reconstruction calls, subset experiments, and
search runs. `RecoveryReport.wall_clock_ms` records measured
wall time for qualification artifacts.

## Strategy and authority boundary

1. Establish fidelity and evaluate baseline + reconstructed queue head per
   check. A failing baseline is `baseline_not_good`; a passing head with
   verified fidelity is `queue_passes` + `not_reproduced`.
2. For a failing check, run Faultline prefix localization over cumulative
   states, preserving the `BoundaryBasis`.
3. Reconstruct the implicated change alone on the baseline: failing alone ->
   `IsolatedFailure`; otherwise bounded delta debugging finds a 1-minimal failing
   subset and verifies every member passes individually and the subset fails
   together -> `Interaction` (neither member blamed independently). A declared
   `expected_failure_signature` also applies to these isolated and subset
   failures and to failures of the remaining queue. When a deciding state is
   skipped, times out, does not apply, or fails without the expected signature,
   the finding is `Unresolved` and no entry is quarantined.

   Every attribution includes the implicated change. When a subset fails without
   it, or an interaction member fails alone, the queue passed with that failing
   part in place, so the failure comes from a missing predecessor (for example in
   a stack of dependent PRs) and the finding is `Unresolved`.

   Two more tests look for a missing predecessor. An interaction is reported only
   if the queue up to the implicated change passes once any one member is removed.
   After an interaction was found, a remaining failure is tested again with the
   held-out interactions put back together, each without one member, in every
   combination. The queue up to the implicated change must then fail, and must
   pass again once any one blamed change is removed; if it still fails, something
   else breaks it and it proves nothing about that change. The blamed changes are
   also tried with only the restored members, where a pass clears them. If one of
   these states does not give the expected result, the finding is `Unresolved`.
   These tests count toward `max_subset_experiments`.
   The cases they cannot separate are listed under [Known limits](#known-limits).
4. Remove attributed entries, including interaction sets, and continue residual
   diagnosis for multiple independent faults. `Unresolved` and `BudgetExhausted` stay explicit.
5. Propose a `RecoveryPlan` only when diagnosis is `Complete`, fidelity is
   verified, findings are confident, unresolved entries are absent, and policy
   boundary/signature requirements are met. `Refused` and `NoAction` outcomes are
   not actionable.
6. Verification recomputes the evidence fingerprint and reconstructs the kept
   queue, probing every check; only all-`Pass` results yield `Verified`.

`Refused`, `StaleEvidence`, `RecoveryFailed`, and `DiagnosisInconclusive`
outcomes are never reported as recovered. A queue controller may act on a
`Proposed` plan only after its own policy accepts the evidence and the
reconstructed queue is verified.

## Qualified scenarios (fixtures, live predicates)

These scenarios use the `squash` strategy. The `merge` and `rebase` strategies
are covered by smaller tests that diagnose and recover a queue with one bad PR
over real Git states, with check results decided inside the test
(`crates/faultline-qual/tests/queue_honesty.rs`).

| Scenario | Outcome | Predicate executions | Notes |
|----------|---------|----------------------|-------|
| One bad PR | Verified recovered queue | 8 vs 20 naive sequential | 1 subset experiment; isolated failure |
| Two independent bad PRs | Both isolated, verified | 14 vs 20 naive | 2 search runs, 2 subset experiments, 6 cache reuses |
| Two individually passing incompatible PRs | Interaction `{pr-05, pr-14}`, verified | 21 | 21 bounded subset experiments; each member passes alone |
| Repaired regression + later fault | Both isolated | 14 | Transient and persistent markers |
| Multiple checks + multi-commit PR | Per-check findings, verified | 20 | Map synthetic states to PR entry ids |
| Unapplicable conflicting edits | Refused `UnapplicableChange` | 0 | No blame assigned |
| Tight probe budget | Refused `BudgetExhausted` | <= 3 | Budget never exceeded |
| Wrong/missing failed commit | `FidelityMismatch` / `FidelityUnverified`, refused | 0 | No attribution without fidelity |
| Reconstructed queue passes | `QueuePasses` + `NotReproduced`, no action | endpoints | Non-reproduction distinguished from transience |
| Failure signature mismatch | `MechanismUnverified`, outcome `DiagnosisInconclusive` (exit `3`), plan refused | endpoints | Different failure mechanism not substituted |
| Supplied CI evidence | Reused with identity checks; invalidated on mismatch | reduced vs cold run | Rejections recorded; tree-equivalent head marked explicitly |
| CLI diagnose + verify | Recovery report + verification artifact; stale generation detected | live fixture | External interface without Rust |

Qualification counts are deterministic and platform-independent; wall-clock
measurements vary by host.

## GitHub adapter, replay, and shadow pilot

See [`merge-queue-pilot.md`](merge-queue-pilot.md) for the read-only GitHub
adapter, callable shadow workflow, actual cargo-allow failed merge-group
replays, production pilot boundaries, and measured local results.

## Known limits

- Synthetic state integration supports squash, merge, and rebase trees, but
  fidelity is compared by tree content. History-sensitive checks (for example
  predicates inspecting commit parents or dates) require commit-identity
  evidence or may observe a different result on synthetic commits.
- Environment equivalence is represented by an explicit fingerprint supplied by
  the adapter; Faultline does not discover toolchain or CI environment identity
  automatically.
- A PR stacked on a PR that breaks the check by itself fails with it and without
  it. Results alone cannot tell this from a second independent fault, so such a
  PR is reported as an `IsolatedFailure` unless `expected_failure_signature`
  separates the two failures.
  The same holds for a PR that needs every member of an interaction, because the
  complete interaction always fails.
- A PR that breaks the queue and also fails alone is reported as an
  `IsolatedFailure`. It may instead conflict with one earlier PR and fail alone
  only because it needs another. For example, in `[a, x, b]`, `x` and `b` fail
  together and `b` needs `a`. Removing `b` does repair the queue, but the report
  does not name `x`. Ruling this out would take about one more probe per earlier
  PR for every ordinary fault. A declared `expected_failure_signature` can
  separate the two failures.
- An interaction is `Unresolved` when removing one member does not repair the
  queue: the implicated change also fails with another PR, or a PR queued
  before the implicated change is stacked on that member.
- After an interaction was found, a remaining failure is also `Unresolved` when
  another queued PR fails with a member of that interaction, even if the
  remaining failure is a real fault. The queue with that member put back fails
  either way, so a dependency on the member cannot be ruled out.
- Interaction search is bounded. Exhausting `max_subset_experiments` or
  `max_total_probes` during diagnosis yields `BudgetExhausted` and a refusal;
  complete attribution of arbitrary interacting changes is not promised in a
  logarithmic budget.
- If `queue diagnose` finishes the diagnosis but runs out of probe budget during
  verification, the report keeps the `complete` diagnosis and the `proposed`
  plan, `verification` is `null`, and the outcome is `Refused`. If the kept queue
  cannot be rebuilt, `verification` is also `null` and the outcome is
  `RecoveryFailed`. `queue verify` exits `2` without an artifact in both cases.
- A rebuilt queue is verified against the same checks supplied to the
  controller; no automatic merge or queue mutation is performed.
