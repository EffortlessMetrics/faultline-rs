# Merge-queue diagnosis and recovery integration

Use `faultline-rs queue` to diagnose a failed merge group, propose entries
to quarantine, and check the remaining queue. The CLI and the Rust API use
the same `faultline-queue` controller in 0.1.0. Neither changes the queue,
merges a PR or retags a commit.

**Trust the inputs before running either command.** A manifest contains executable
checks. Run them on trusted revisions in an isolated environment with only the
credentials they need. Check the source of any supplied observations and plan.
A fingerprint detects changed inputs. It cannot authenticate the author.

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
  a versioned `RecoveryVerificationArtifact`. Use the original manifest with current
  queue data, never a redacted report as a manifest. A changed queue composition,
  checks, policy, strategy, expected failed commit, generation, environment, or
  supplied evidence fingerprint yields `stale_evidence` and a non-zero exit.
- Use an absolute `--repo <PATH>` before `queue` to override the manifest
  `repo_root`. The default `.` leaves the manifest path in effect.
- Exit 0 means a recovered queue or verified plan. Exit 1 covers refusal,
  failure or stale evidence. Exit 3 means no action or an inconclusive outcome.
  Completed investigations write JSON even for these nonzero outcomes. Exit 2
  signals an execution error and 4 signals invalid input. On Linux an interrupted
  noninteractive probe can exit 130. Use a new output path for each invocation
  so an old file cannot be mistaken for fresh evidence.

## Try it in a temporary repository

Run the following in Bash with the 0.1.0 executable on `PATH` and Git supporting
`merge-tree --write-tree`. A adds a file named `broken`. B adds unrelated
notes. The merge commit models the failed group. The check prints a distinctive
failure signature when the file exists.

```bash
demo=$(mktemp -d)
cd "$demo" || exit 1
git init -q -b main
git config user.name "Queue demo"
git config user.email "demo@example.invalid"
git commit -q --allow-empty -m base
base=$(git rev-parse HEAD)

git switch -q -c change-a
touch broken
git add broken
git commit -q -m "introduce the failure"
a=$(git rev-parse HEAD)

git switch -q -c change-b "$base"
touch notes
git add notes
git commit -q -m "add notes"
b=$(git rev-parse HEAD)

git switch -q -c failed-group "$a"
git merge -q --no-edit "$b"
failed=$(git rev-parse HEAD)
cat > queue.json <<JSON
{
  "schema_version": "0.1.0",
  "repo_root": ".",
  "base": "$base",
  "entries": [{"id":"A","head":"$a"}, {"id":"B","head":"$b"}],
  "expected_failed_commit": "$failed",
  "integration_strategy": "squash",
  "queue_generation": "one",
  "checks": [{
    "id": "unit",
    "probe": {"Shell": {
      "kind": "Test", "shell": "PosixSh", "env": [], "timeout_seconds": 30,
      "script": "if test -e broken; then echo regression; exit 1; fi"
    }},
    "expected_failure_signature": "regression"
  }],
  "policy": {
    "search": {"max_probes": 16},
    "max_total_probes": 16, "max_subset_experiments": 8, "max_diagnosis_rounds": 4,
    "require_failure_signature_match": true
  }
}
JSON
faultline-rs queue diagnose --manifest queue.json --output recovery.json
faultline-rs queue verify --manifest queue.json --plan recovery.json --output verification.json
```

Both commands should exit 0. In `recovery.json`, check that
`outcome.state` is `recovered`, `plan.quarantined_entries` is `["A"]` and
`plan.kept_entries` is `["B"]`. In `verification.json` look for
`verification.outcome` equal to `verified`. This example deliberately compares
the merged tree with the same files reconstructed under squash.

In the same shell, simulate a changed generation. Expect exit 1 with
`verification.outcome` equal to `stale_evidence` in `stale.json`.

```bash
sed 's/"one"/"two"/' queue.json > changed.json
faultline-rs queue verify --manifest changed.json --plan recovery.json --output stale.json
```

Refresh the manifest and diagnose again if the queue changes. The demo and
its reports are in `$demo`.

## Contracts and schemas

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
actual failed merge-group/queue commit `expected_failed_commit`. Use full commit
IDs of the same width (40 or 64 hex digits). Resolve moving references before
capturing the manifest. Keep entry IDs, check IDs and observation IDs nonblank
and unique within their respective lists. Supply at least one check.

Specify positive `search.max_probes` and sample sizes. A probe timeout must
be 1–86,400 seconds, retries 0–10, and stability threshold 0–1. Use an
explicit `max_total_probes` to cap actual launches across the investigation,
including retries and verification. An omitted or null total in JSON leaves
that limit unset. A standalone verification is a separate invocation.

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
`fidelity_mismatch`; a missing or unreadable expected commit yields
`fidelity_unverified` under the default `require_reproduction_fidelity: true`.
Both stop before attribution and refuse recovery. Setting
`require_reproduction_fidelity: false` permits exploratory diagnosis, but a
recovery plan is still refused unless fidelity is verified.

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
- `not_reproduced { observed_checks, reasons }` means all supplied checks
  passed on the reconstructed head. Check `diagnosis.fidelity` separately,
  especially during exploratory runs. Environment, predicate version or
  CI-only inputs can explain a difference without establishing transience.
- `mechanism_unverified` — the check failed but the expected failure signature
  did not match. A different failure during localization or subset testing
  cannot establish the target transition either. With no signature supplied,
  attribution rests on check outcomes. To require a match for each failing
  check, enable `require_failure_signature_match`.
- A skipped or indeterminate check cannot establish that the head passed.
  A retry batch with conflicting classes is indeterminate even when the
  stability threshold would admit a majority.
- `fidelity_not_established` / `baseline_not_good` / `incomplete` — explicit
  stopping reasons.

## Evidence reuse and cost accounting

`supplied_observations` lets an adapter pass prior CI observations. Reuse
requires matching all material identity fields: repository, commit, tree,
check id + check-definition fingerprint (including probe script/env/timeout),
environment fingerprint, and—for failing observations with an expected
signature—failure signature. The report records rejected candidates in
`diagnosis.rejected_evidence`. Both evidence lists and the counters include
checks first evaluated during final verification. Conflicting usable results for the same check
and state trigger fresh execution. A retry policy also requires fresh attempts.
Treat manifests, local caches and reports as sensitive. The CLI redacts probe
environment values and scrubs common secret patterns by default. Inspect all
fields, including custom IDs and paths, before sharing.

A supplied observation for the actual `expected_failed_commit` may be reused for
the reconstructed full-queue head only when fidelity is verified by tree
equality; the record explicitly marks equivalence as
`tree_equivalent_expected_head` rather than pretending commit identity is
equal. Other commits require exact commit + tree identity.

`QueueAccounting` separates:

- `predicate_executions` (all new launches), including the subsets
  `prefix_search_executions` and `verification_executions` as well as endpoint
  and subset probes,
- `reused_observations` (supplied CI evidence accepted) and
  `rejected_supplied_observations`,
- `cache_reuses` (in-investigation observation cache),
- `integration_calls` (queue reconstruction/subset states), `checkouts`,
  `subset_experiments`, `search_runs`, and `total_probe_duration_ms`.

`BaselineComparison` ships naive-sequential and ideal-binary probe counts
alongside actual executions, prefix-search executions, verification executions,
cache reuses, supplied-observation reuses, reconstruction calls, subset
experiments, and search runs. `RecoveryReport.wall_clock_ms` records measured
wall time for qualification artifacts.

## Strategy and authority boundary

1. Establish fidelity and evaluate baseline + reconstructed queue head per
   check. A failing baseline is `baseline_not_good`; a passing head with
   verified fidelity is `queue_passes` + `not_reproduced`.
2. For a failing check, run Faultline prefix localization over cumulative
   states, preserving the `BoundaryBasis`. The baseline plus one cumulative
   state per entry defines the search order, even with merges and multi-commit
   rebases.
3. Reconstruct the implicated change alone on the baseline: failing alone ->
   `IsolatedFailure`; otherwise bounded delta debugging finds a 1-minimal failing
   subset and verifies every member passes individually and the subset fails
   together -> `Interaction` (neither member blamed independently).
4. Remove attributed entries and continue residual diagnosis for multiple
   independent faults. `Unresolved` and `BudgetExhausted` stay explicit.
5. Propose a `RecoveryPlan` only when diagnosis is `Complete`, fidelity is
   verified, findings are confident, unresolved entries are absent, and policy
   boundary/signature requirements are met. `Refused` and `NoAction` outcomes are
   not actionable.
6. Verification recomputes the evidence fingerprint and checks that kept and
   quarantined entries partition the original queue in order. It confirms
   the original failed tree, reconstructs the kept queue and requires every
   check to pass. The same invocation may reuse an eligible observation.
   A standalone plan checks the proposed partition. It does not rerun the
   original attribution search or certify who made the proposal.

`Refused`, `StaleEvidence`, `RecoveryFailed`, and `DiagnosisInconclusive`
outcomes are never reported as recovered. A queue controller may act on a
`Proposed` plan only after its own policy accepts the evidence and the
reconstructed queue is verified.

## Qualified scenarios (fixtures, live predicates)

| Scenario | Outcome | Predicate executions | Notes |
|----------|---------|----------------------|-------|
| One bad PR | Verified recovered queue | 8 vs 20 naive sequential | 1 subset experiment; isolated failure |
| Two independent bad PRs | Both isolated, verified | 14 vs 20 naive | 2 search runs, 2 subset experiments, 7 cache reuses |
| Two individually passing incompatible PRs | Interaction `{pr-05, pr-14}`, verified | 20 | 20 bounded subset experiments; each member passes alone |
| Repaired regression + later fault | Both isolated | 14 | Transient and persistent markers |
| Multiple checks + multi-commit PR | Per-check findings, verified | 20 | Map synthetic states to PR entry ids |
| Unapplicable conflicting edits | Refused `UnapplicableChange` | 0 | No blame assigned |
| Tight probe budget | Refused `BudgetExhausted` | <= 3 | Budget never exceeded |
| Wrong/missing failed commit | `FidelityMismatch` / `FidelityUnverified`, refused | 0 | No attribution without fidelity |
| Reconstructed queue passes | `QueuePasses` + `NotReproduced`, no action | endpoints | Non-reproduction distinguished from transience |
| Failure signature mismatch | `MechanismUnverified`, inconclusive, refused | endpoints | Different failure mechanism not substituted |
| Supplied CI evidence | Reused with identity checks; invalidated on mismatch | reduced vs cold run | Rejections recorded; tree-equivalent head marked explicitly |
| CLI diagnose + verify | Recovery report + verification artifact; stale generation detected | live fixture | External interface without Rust |

These counts describe the listed fixtures and policies. They are not runtime
guarantees. Wall-clock time varies by host.

## GitHub adapter, replay, and shadow pilot

Production shadow operation is excluded from 0.1.0 ([#121](https://github.com/EffortlessMetrics/faultline-rs/issues/121)).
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
- Interaction search is bounded. Exhausting `max_subset_experiments` or
  `max_total_probes` yields `BudgetExhausted` and a refusal; complete
  attribution of arbitrary interacting changes is not promised in a logarithmic
  budget.
- A rebuilt queue is verified against the same checks supplied to the
  controller; no automatic merge or queue mutation is performed.
