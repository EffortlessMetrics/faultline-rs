# Reference GitHub merge-queue adapter, replay, and shadow pilot

This document describes the reference integration between a merge-only GitHub
CI workflow and Faultline's externally callable queue diagnosis. It is an
**integration component and shadow-mode pilot**, not a production queue
controller: it never removes PRs, mutates a merge queue, publishes Checks, or
merges commits.

## Components and authority

| Component | Path | Role |
|-----------|------|------|
| Read-only GitHub adapter | `tools/merge_queue/github_adapter.py` | Builds versioned queue manifests from merge-group incidents/events, resolves ordered PR head identities through read-only GET requests when needed, optionally collects completed check-run evidence with full identity binding, and runs bounded shadow investigations. |
| Reference shadow workflow | `.github/workflows/merge-queue-shadow.yml` | Callable/manual workflow in shadow mode with read-only permissions, exact-head checkout, concurrency cancellation by queue generation, cache-backed deduplication state, timeout, and artifact upload. |
| External CLI | `faultline-rs queue diagnose` / `queue verify` | Runs diagnosis/recovery-plan verification and emits versioned JSON contracts. Queue mutation authority remains outside Faultline. |
| Qualified fixtures | `faultline-qual/tests/queue_recovery.rs`, `queue_contract.rs`, `faultline-rs/tests/queue_cli.rs` | Automated live-predicate qualification; not production measurements. |

The adapter makes only read-only GitHub GET requests. The reference workflow
declares `contents: read` and `actions: read` and never receives a merge-queue
mutation token. Before invoking Faultline, the adapter removes GitHub/Actions
token variables and credential-like environment variables from the probe
environment, so investigated code does not inherit queue-management
credentials. In production, run the job on an isolated/ephemeral runner (or
container) without queue write credentials; the workflow is a reference
starting point, not a substitute for runner isolation policy.

## Bounded, deduplicated, cancellable shadow operation

- **Bounded**: the workflow job has a 15-minute ceiling and passes a 600-second
  subprocess timeout; the manifest policy bounds predicate executions, subset
  experiments, and diagnosis rounds. On timeout or cancellation the adapter
  kills the child process tree and records `timed_out` / `cancelled`; it does
  not leave an unbounded investigation running.
- **Deduplicated**: the manifest SHA-256 keys a cached shadow artifact under the
  state directory. A repeated invocation for the same manifest (including
  evidence and policy) returns the cached artifact with `deduplicated: true`
  without invoking Faultline again. An exclusive lock prevents concurrent
  duplicate investigations; stale locks expire after the configured TTL.
  `--force` deliberately re-runs.
- **Cancellable**: workflow concurrency is grouped by repository and queue
  generation with `cancel-in-progress: true`; the adapter traps termination
  signals, kills the child tree, writes a cancelled artifact, and exits.
- **Stale-generation safe**: before diagnosis the adapter checks the manifest
  generation against the current generation input and checks that the
  checked-out HEAD equals the expected failed merge-group head. A mismatch
  records `stale_generation` and exits `3` without probing. Faultline also
  fingerprints the full manifest/evidence and refuses stale recovery plans.
- **Shadow only**: the report artifact carries `"mode": "shadow"` and
  `"authority": "none"`. It embeds the Faultline `RecoveryReport` and is
  advisory; downstream automation must not treat it as authorization to mutate
  a queue or PR.

## Shadow workflow deployment

A merge-only CI workflow can call the reusable workflow from a failed
merge-queue job after capturing the exact merge-group head, base, ordered PR
head entries, check specification, and reproduction command (for example as a
small incident JSON artifact or inline input). The caller supplies a
`queue_generation` value derived from the live queue composition and an
`environment_fingerprint` describing the runner/toolchain that produced any
supplied CI observations.

```yaml
# In the caller's merge_group workflow, after the required check fails:
uses: EffortlessMetrics/faultline-rs/.github/workflows/merge-queue-shadow.yml@<reviewed-ref>
with:
  incident_json: ${{ needs.capture-incident.outputs.incident_json }}
  head_sha: ${{ github.event.merge_group.head_sha }}
  queue_generation: ${{ needs.capture-incident.outputs.queue_generation }}
  environment_fingerprint: ${{ needs.capture-incident.outputs.environment_fingerprint }}
```

An incident JSON can be a full `schema_version: 0.1.0` queue manifest or an
incident payload accepted by `tools/merge_queue/github_adapter.py`, such as the
checked-in replay incidents under `docs/examples/merge-queue-cargo-allow-*.json`.
The adapter validates the manifest before running and can also be used locally:

```bash
python3 tools/merge_queue/github_adapter.py manifest \
  --incident docs/examples/merge-queue-cargo-allow-43440661101.json \
  --repo-root /path/to/cargo-allow \
  --environment-fingerprint linux-ubuntu-24.04-python3.12 \
  --output queue-manifest.json

python3 tools/merge_queue/github_adapter.py shadow \
  --incident docs/examples/merge-queue-cargo-allow-43440661101.json \
  --repo-root /path/to/cargo-allow \
  --environment-fingerprint linux-ubuntu-24.04-python3.12 \
  --faultline ./target/debug/faultline-rs \
  --state-dir .faultline-shadow-state \
  --timeout-seconds 600 \
  --output shadow-report.json
```

The workflow uploads `merge-queue-shadow-report.json`. A later, explicitly
authorized production phase may consume a `Recovered` outcome and a
`Proposed` plan as evidence; it must perform its own policy check and queue
mutation outside Faultline, and must reject `Refused`, `StaleEvidence`,
`RecoveryFailed`, `DiagnosisInconclusive`, and `NoAction` artifacts.

## Actual failed merge-queue replays

Historical failed `merge_group` workflow runs were located in the
`EffortlessMetrics` organization with still-available revisions and check
evidence. The selected read-only replays use the real failed merge-group commit,
real PR head commit, and the real failed job predicate
(`python3 scripts/test-merge-group-lifecycle.py`, check/check-run name
`queue-subject`) from `EffortlessMetrics/cargo-allow`. Incident inputs are
checked in at:

- `docs/examples/merge-queue-cargo-allow-43440661101.json`
- `docs/examples/merge-queue-cargo-allow-43530218125.json` (historical run `43530218125`)

Raw shadow artifacts (including the embedded Faultline reports) are checked in
alongside them as
`docs/examples/merge-queue-replay-cargo-allow-43440661101.report.json` and
`docs/examples/merge-queue-replay-cargo-allow-43530218125.report.json`.

Replay environment: WSL2 Ubuntu 24.04.3, x86_64, Python 3.12.3, Linux native
filesystem copy of the cloned repository, local debug build of `faultline-rs`
`0.1.0`. Wall-clock times include Git worktree/materialization and are local
measurements, not production CI timings. Probe duration is summed raw predicate
time; queue reconstruction and checkouts are reported separately.

### Case 1 — persistent regression in PR #4784 (run 43440661101)

| Field | Observed |
|-------|----------|
| Failed merge-group run / job | `43440661101` / `queue-subject` (`131937114337`, failure) |
| Baseline / failed merge-group head | `4adbca9d...` / `04201b75...` |
| Ordered entry | `pr-4784` head `cacda98e...` (tree matches failed head tree `da9d23c5...`) |
| Strategy / fidelity | `squash`; fidelity `verified` (reconstructed tree == failed tree) |
| Predicate | `python3 scripts/test-merge-group-lifecycle.py`, expected signature `AssertionError` |
| Original failure reproduced? | Yes — reconstructed head failed with `AssertionError` (`reproduction: reproduced`, `mechanism_verified: true`) |
| Attribution | `IsolatedFailure` on `pr-4784`; reconstructed-entry test failed alone; boundary basis `exhaustive` for the one-entry queue |
| Proposed recovery | Quarantine `pr-4784`, keep `[]` (`Proposed`) |
| Reconstructed queue verification | `Verified`: empty queue at baseline passed `queue-subject`; outcome `Recovered` (CLI exit `0`) |
| Accounting | `predicate_executions: 2` (baseline + implicated state), `subset_experiments: 1`, `search_runs: 1`, `integration_calls: 1`, `checkouts: 4`, `cache_reuses: 5`, `verification_executions: 0` (verification reused cached endpoint), `total_probe_duration_ms: 5111`, `wall_clock_ms: 6256` |
| Supplied historical CI evidence | Base pass (`check-run 131805673030`) and head failure (`job 131937114337`, signature `AssertionError`) were present in the incident, with `check_fingerprint` matching, but were rejected (`rejected_supplied_observations: 2`) because the historical GitHub-hosted runner environment was not equivalent to the replay environment fingerprint. No probes were falsely avoided. |
| Agreement with eventual resolution | Agreed on the offending change: the later commit `a137701a` (#4783) dropped `persist-credentials` from the `clippy-stable` checkout; a later check run at the same merge-group head `04201b75...` (`43441103079` / `131938601152`) passed. |

For this single-PR historical queue, naive sequential testing is already one
entry; Faultline used two predicate runs (baseline + reconstructed entry,
~5.1 s probe time, ~6.3 s wall) to produce causal attribution and a verified
reconstructed queue rather than saving probe count against a 1-entry theoretical
baseline. It does demonstrate end-to-end reproduction, attribution, recovery
verification, and explicit non-reuse of environment-unverified CI evidence.

### Case 2 — stacked PR on an already-broken baseline (run 43530218125)

| Field | Observed |
|-------|----------|
| Failed merge-group run / job | `43530218125` / `queue-subject` (`132245762125`, failure) |
| Baseline / failed merge-group head | `04201b75...` / `53af3978...` |
| Ordered entry | `pr-4778` head `da3b0ed6...` (tree matches failed head tree `891b8fd0...`) |
| Fidelity / reproduction | fidelity `verified`; baseline itself failed `queue-subject` with `AssertionError`; `reproduction: baseline_not_good` |
| Attribution / plan / outcome | No attribution; plan `Refused` (`diagnosis status is BaselineNotGood, not Complete`); outcome `Refused` (CLI exit `1`) |
| Accounting | `predicate_executions: 1` (baseline only), `total_probe_duration_ms: 2494`, `wall_clock_ms: 2736`; historical supplied observation rejected for environment mismatch (`rejected_supplied_observations: 1`) |
| Agreement with eventual resolution | Correctly refused to blame `pr-4778`; the baseline had already failed the same check and was later fixed by `#4783` (`a137701a`), not by changing `pr-4778`. This is a real "unhelpful/inconclusive for attribution but honest" case: Faultline cannot attribute a stacked PR when the declared good baseline is already bad. |

The replay demonstrates why baseline failure is reported explicitly and why a
recovery plan is refused instead of misattributing the top PR.

### Scope of historical evidence

- The selected historical failures were single-PR merge groups; no historical
  multi-fault or interaction merge-group failure with recoverable revisions and
  check evidence was identified in the scanned repositories. Multi-fault and
  interaction behavior remains qualified against disposable representative
  queues with live predicates (20-PR fixtures), which is a documented coverage
  difference rather than a production measurement.
- Original GitHub-hosted runner images, toolchain packages, caches, and timing
  are not bit-for-bit reproduced. Tree fidelity and failure-signature
  reproduction were established; supplied CI observations were intentionally
  rejected when environment identity did not match. A production pilot should
  run in the same controlled runner image/digest so historical or completed
  observations can be reused safely.
- Wall-clock measurements include local filesystem/Git worktree overhead and
  are not claimed as production CI savings. Aggregate compute is reported as
  predicate execution count and summed probe duration, with reconstruction,
  checkout, cache reuse, verification, and reuse counts separated in the
  artifact.

## What the production pilot still needs to establish

1. Invoke the shadow workflow from a real merge-only CI failure path in an
   authorized repository without queue-write credentials, and retain artifacts
   per queue generation.
2. Pin and publish the runner/toolchain environment fingerprint so equivalent
   completed CI observations can be accepted without weakening identity checks
   (with mismatch rejection still visible in `rejected_evidence`).
3. Measure actual wall-clock/compute savings and false-refusal rates on real
   failed queues before any queue mutation is authorized.
4. Obtain explicit authorization before enabling any controller that acts on a
   `Proposed` plan; Faultline itself remains diagnosis/plan/verification only.
