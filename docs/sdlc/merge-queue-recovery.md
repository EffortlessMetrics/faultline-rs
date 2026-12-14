# Reference merge-queue recovery integration

The `faultline-queue` crate is the reference controller that turns Faultline's
diagnostic evidence into a proposed merge-queue recovery plan. It is private in
this workspace until the integration contract is published; it is exercised
against real Git fixture repositories by `faultline-qual/tests/queue_recovery.rs`.

## Authority boundary

- The controller **diagnoses and verifies**; it does not mutate an external
  queue, merge a PR, or retag a commit.
- `recover()` produces a serializable `RecoveryReport` containing the
  diagnosis, a `RecoveryPlan`, the verification result, the outcome, detailed
  experiment records, and comparative compute measurements.
- A queue controller may act on a `Proposed` plan only after its own policy
  accepts the evidence and the reconstructed queue is verified. `Refused`,
  `StaleEvidence`, `DiagnosisInconclusive`, and `RecoveryFailed` outcomes are
  not actionable.

## Inputs and reconstruction

A `QueueDiagnosisRequest` supplies the known-good baseline commit, ordered
`QueueEntry` values (PR identity + head commit), one or more named checks
(`ProbeSpec`), and a `QueueDiagnosisPolicy`.

`QueueIntegrationPort::integrate` materializes cumulative synthetic states for
any ordered subset without mutating the caller's checked-out branch. The Git
adapter implements it deterministically with `git merge-tree --write-tree` and
`git commit-tree`, using fixed author/committer metadata so the same baseline
and entry subset always produce the same commits and observations can be reused
by content identity. A subset that cannot be merged (conflict, missing object)
returns `FaultlineError::Integration`, which the controller reports as
`UnapplicableChange` rather than blaming a PR.

## Strategy

1. Evaluate the baseline and full queue head for every check. A failing baseline
   is `BaselineNotGood`; a passing head is `QueuePasses`.
2. For a failing check, run Faultline prefix localization over the cumulative
   synthetic states. The boundary basis (`observed_adjacent`,
   `sampled_no_contradiction`, `exhaustive`) is preserved on the finding.
3. Test the implicated change reconstructed alone on the baseline:
   - failing alone -> `AttributionBasis::IsolatedFailure`;
   - passing -> run bounded delta debugging over the failing prefix to find a
     1-minimal failing subset, then verify every member passes individually and
     the subset fails together -> `AttributionBasis::Interaction`;
   - indeterminate/unusable or budget exhausted -> `AttributionBasis::Unresolved`.
4. Remove attributed entries from the active queue and repeat, so multiple
   independent faults are found without restarting diagnosis from scratch.
   Observations, materializations, and completed subset outcomes are cached by
   content identity (`accounting.cache_reuses`).
5. Propose a `RecoveryPlan`. Low-confidence findings, unresolved attribution,
   non-`Complete` statuses, and — when policy requires verification — findings
   whose only support is `observed_adjacent` are refused.
6. `verify_recovery` first recomputes the evidence fingerprint and returns
   `StaleEvidence` if the queue composition or checks changed. Otherwise it
   reconstructs the kept entries and probes every check; only all-`Pass`
   results yield `Verified`.

Interactions are quarantined as a set and explicitly noted; neither member is
labelled an independent failure. Reconstructed changes that cannot be applied
and budget exhaustion remain explicit refusals.

## Qualified scenarios (20 PRs, live predicates)

| Scenario | Outcome | Predicate executions | Notes |
|----------|---------|----------------------|-------|
| One bad PR | Verified recovered queue | 8 vs 20 naive sequential | 1 subset experiment; isolated failure |
| Two independent bad PRs | Both isolated, verified | 14 vs 20 naive | 2 search runs, 2 subset experiments, 7 cache reuses |
| Two individually passing incompatible PRs | Interaction `{pr-05, pr-14}`, verified | 20 | 20 bounded subset experiments; each member passes alone |
| Repaired regression + later fault | Both isolated as changes that fail alone | 14 | Transient and persistent markers |
| Multiple checks + multi-commit PR | Per-check findings, verified | 20 | Map synthetic states to PR entry ids |
| Unapplicable conflicting edits | Refused `UnapplicableChange` | 0 | No blame assigned |
| Tight probe budget | Refused `BudgetExhausted` | <= 3 | Budget never exceeded |

Measurements are Windows live-fixture runs from the qualification suite; probe
counts are deterministic and platform-independent, while wall-clock times vary.
The artifact's `comparison` field records naive sequential probes, ideal binary
probes, actual predicate executions, prefix-search executions, and cache reuses
for each investigation.

## Known limits

- Synthetic state integration is squash-style (one cumulative state commit per
  entry); original PR merge/squash/rebase topology reduces to the PR head tree.
  Multi-commit PR branches are qualified; original merge-commit topology is not
  separately exercised.
- Interaction search is bounded. Exhausting `max_subset_experiments` or
  `max_total_probes` yields `BudgetExhausted` and a refusal; complete
  attribution of arbitrary interacting changes is not promised in a logarithmic
  budget.
- Reconstructed-change tests validate behavior on the controller's baseline and
  queue order; a change whose failure depends on environment or on an
  unmodelled change cannot be attributed by this mechanism.
- A rebuilt queue is verified against the same checks supplied to the
  controller; no automatic merge is performed.
