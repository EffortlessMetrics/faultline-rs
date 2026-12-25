# How Localization Works

This page explains the core algorithm that faultline uses to narrow a regression window: binary narrowing with honest outcome classification and confidence scoring.

## The problem

Given a linear sequence of Git commits between a known-good and known-bad revision, faultline needs to find where the regression was introduced. Each commit can be probed by running the operator's predicate (a test or build command), but probing is expensive — it requires checking out the revision and executing the command. The goal is to minimize the number of probes while producing an honest result.

## Binary narrowing

Faultline uses a binary search strategy adapted for the realities of real-world Git history, where commits can be untestable, predicates can time out, and evidence can be non-monotonic.

### Boundary probing

The algorithm starts by probing the two boundary commits:

1. **First commit** in the sequence (expected to pass)
2. **Last commit** in the sequence (expected to fail)

These boundary probes establish the initial pass/fail pair. Both are always probed before any interior commit. If the first commit does not pass or the last commit does not fail, the run stops with exit code `4` and writes no report.

### Midpoint selection

Once boundaries are established, the algorithm finds the tightest pass/fail boundary pair — the highest-index passing commit and the lowest-index failing commit above it. It then collects all unobserved commits between these boundaries and selects the **median** as the next probe target.

This is classic binary search: each probe halves the remaining candidate window. For a sequence of N commits, the algorithm converges in O(log N) probes in the ideal case.

### Termination conditions

The algorithm stops probing when any of these conditions is met:

- The pass/fail boundary is adjacent (no unobserved commits between them) — the regression is pinpointed
- The commit limit (`max_probes`) is reached. It counts commits with a result, including the two boundaries, not predicate executions; see [Search flags](../reference/cli-flags.md#search-flags)
- No unobserved candidates remain between the boundaries

## Where each probe runs

Each probe runs in a temporary Git worktree at `.faultline/scratch/<id>` inside the repository. It is created for one execution and removed afterwards. Your own checkout and branch are not changed.

The worktree contains only the files tracked in the probed commit:

- Untracked, ignored, and uncommitted files are absent. Give a helper script an absolute path.
- Submodules are not populated. faultline prints a warning when a probed commit has a `.gitmodules` file. Without preparation, a predicate that needs a submodule can fail from the commit that added it, and that commit is then reported as the first bad one.
- The repository's `post-checkout` hook does not run, and sparse-checkout settings do not apply. In a partial clone, Git may fetch missing files.

To use submodules, let the predicate initialize them and skip the commit if that fails. In a POSIX shell:

```bash
faultline-rs --good GOOD_COMMIT --bad HEAD \
  --cmd '(git submodule update --init --recursive || exit 125) && cargo test'
```

This can use the network for each probe, and it records the submodules in the repository's shared Git configuration.

### Files in parent directories

Because the worktree is inside your repository, a tool that searches parent directories can find files from your own checkout, including uncommitted ones. This happens when the probed commit lacks a file of its own. Examples are Cargo configuration and workspace discovery, `rust-toolchain` files, `node_modules`, and pytest configuration. The result can be a good boundary that fails, or a wrong first-bad commit.

To prevent this, run faultline from the repository root on a separate clone with no files checked out, in a directory whose parents hold no such files:

```bash
git clone --no-checkout . ../faultline-isolated
faultline-rs --repo ../faultline-isolated \
  --good "$(git rev-parse GOOD_COMMIT)" --bad "$(git rev-parse HEAD)" \
  --cmd "cargo test"
```

Pass commit SHAs, as above, because the clone does not have all your local branch names. Do not use a clone with a commit checked out: probes would then find that commit's files. The clone has no CODEOWNERS file in its working tree, so owner hints come from recent authors instead.

## Outcome classification

After probing completes, faultline classifies the result into one of three outcome types. This classification is the core of faultline's "honest over impressive" design principle — it never claims more precision than the evidence supports.

### FirstBad

The ideal outcome. The algorithm found an adjacent pass/fail pair with no ambiguity between them:

- The commit at the lower index passed
- The commit at the upper index failed
- No skipped, indeterminate, or unobserved commits exist between them

The upper commit is reported as the first-bad commit. Confidence is **high** (score 95), or **medium** (score 65) if any observation in the run was unstable across `--retries`.

#### What a `FirstBad` claim rests on

Binary narrowing stops as soon as the tightest observed pass/fail pair is adjacent, so on its own it cannot see a failure that a later commit repairs or an earlier failure masked by a passing revision. `FirstBad` therefore carries an explicit `basis` that states what was observed and what remains unexamined:

- `observed_adjacent { unexamined: N }` — the reported last-good/first-bad pair was directly observed; `N` revisions in the sequence were never probed, so no claim is made outside the observed interval. This is the cheap default.
- `sampled_no_contradiction { probed: P, unexamined: N }` — bounded verification spent `P` probes without finding a contradiction. `N` revisions remain unexamined; failing to find a repair does **not** prove its absence. Finding a contradiction instead yields `SuspectWindow` / `Inconclusive` with `NonMonotonicEvidence` and low confidence.
- `exhaustive` — every revision in the supplied sequence was observed and no non-monotonic contradiction was found. This establishes the pass/fail/skip pattern for this predicate over these linear states, not arbitrary interactions between changes.

Verification modes are explicit and opt-in:

- `--monotonicity off` (default) is the cheap path.
- `--monotonicity sample` (or `--verify-monotonicity`) spends up to 8 sampling probes in the unobserved tail; `sample:N` sets that limit explicitly. If a sample contradicts the boundary, sampling stops and narrowing resumes to close the new gap. Those probes do not count against `N`, only against `max_probes`; if that budget runs out first, the outcome is `Inconclusive`.
- `--monotonicity exhaustive` observes every unobserved revision until none remain or `max_probes` is reached. If the budget cuts the scan short, the basis remains `sampled_no_contradiction` with the unexamined count; it is never reported as exhaustive.

Confidence describes the evidence for the reported pair, not the absence of other faults. More expensive investigation should be driven by evidence, requested guarantees, or explicit policy budgets.

### SuspectWindow

The algorithm found a pass/fail boundary, but there is ambiguity within the window. Reasons include:

- **SkippedRevision** — a commit between the boundaries returned exit code 125 (untestable)
- **IndeterminateRevision** — a commit between the boundaries timed out or produced an ambiguous result
- **NonMonotonicEvidence** — a failing commit appears at a lower index than a passing commit, suggesting the regression is not a clean transition

The reasons can also include **MaxProbesExhausted** when the commit limit was reached.

When non-monotonic evidence is present, or any observation was unstable, confidence is **low** (score 25). Otherwise, suspect windows get **medium** confidence (score 65).

### Inconclusive

The search stopped before the boundary was closed. Reasons include:

- **NeedsMoreProbes** — unobserved commits remain between the boundaries but the commit limit was reached
- **MaxProbesExhausted** — `max_probes` was reached before convergence
- **NonMonotonicEvidence** — a failing commit was also observed before a passing one

`MissingPassBoundary` and `MissingFailBoundary` can appear when the localization library is used directly. The command stops earlier, during boundary probing, in those cases.

An Inconclusive result means the operator should either increase `--max-probes`, improve the predicate's reliability, or manually investigate the commit range.

## Confidence scoring

`FirstBad` and `SuspectWindow` carry a `Confidence` value with a numeric `score` (0–100) and a human-readable `label`. `Inconclusive` has none:

| Level | Score | Label | When |
|-------|-------|-------|------|
| High | 95 | `high` | `FirstBad` with stable observations |
| Medium | 65 | `medium` | `FirstBad` with an unstable observation, or a suspect window with skipped or indeterminate commits, monotonic evidence, and stable observations |
| Low | 25 | `low` | Suspect window with non-monotonic evidence or an unstable observation |

Confidence is a property of the evidence, not a probability. A high-confidence result means the evidence cleanly supports the conclusion. A low-confidence result means the evidence is contradictory and the window should be treated as a starting point for manual investigation.

## Ambiguity reasons

Each non-FirstBad outcome includes a list of `AmbiguityReason` values explaining why the result is not exact:

| Reason | Meaning |
|--------|---------|
| `MissingPassBoundary` | No passing observation was recorded |
| `MissingFailBoundary` | No failing observation was recorded |
| `NonMonotonicEvidence` | A fail was observed before a pass in sequence order |
| `SkippedRevision` | A commit returned exit 125 (untestable) |
| `IndeterminateRevision` | A commit timed out or was operationally ambiguous |
| `UntestableWindow` | The entire window is untestable. Defined in the schema but not produced by version 0.1.0 |
| `BoundaryValidationFailed` | The good/bad boundaries did not validate as expected. Defined in the schema but not produced by version 0.1.0; the run stops with exit code `4` instead |
| `NeedsMoreProbes` | Unobserved commits remain in the window |
| `MaxProbesExhausted` | The `--max-probes` limit was reached |

Multiple reasons can apply simultaneously. For example, a result might be `Inconclusive` with both `NeedsMoreProbes` and `MaxProbesExhausted` if the limit was reached before the window could be fully explored.

## Putting it together

A typical localization session proceeds as:

1. Build the revision sequence from `git rev-list` between good and bad. The commits must form a single line; if the range contains merged branches, the run stops with exit code `4` and suggests `--first-parent`, which follows only the first parent of each merge
2. Probe the first commit → expect Pass
3. Probe the last commit → expect Fail
4. Binary-narrow: pick the median unobserved commit between the tightest pass/fail pair
5. Record the observation and repeat from step 4
6. When termination is reached, classify the outcome and compute confidence
7. Emit the `AnalysisReport` with all observations, the outcome, and the confidence score

The result is always honest: if the evidence is clean, you get `FirstBad` with high confidence. If it's messy, you get a `SuspectWindow` or `Inconclusive` with the reasons why, so you know exactly where to look next.
