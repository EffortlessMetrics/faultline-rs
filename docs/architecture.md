# Architecture

## High-level shape

Faultline uses a ports-and-adapters architecture. Its public surface includes
one CLI, two application crates, four domain crates, a crate defining five
ports, six adapters and a shared report loader. The [crate map](crate-map.md)
lists the dependencies and three private workspace members.

```text
faultline-rs
  ├─ faultline-queue ──► faultline-app
  ├─ faultline-app
  └─ faultline-loader

Domain        faultline-localization, faultline-surface, faultline-types, faultline-codes
Ports         faultline-ports
Git adapter   faultline-git         HistoryPort, CheckoutPort, QueueIntegrationPort
Execution     faultline-probe-exec  ProbePort
Persistence   faultline-store       RunStorePort
Reports       faultline-render, faultline-sarif, faultline-junit
```

A history search asks Git for a revision sequence. A queue search supplies
the baseline plus one cumulative state per ordered entry. It can therefore
use the same localization engine across squash, merge and rebase histories.
The queue controller checks reproduction, tests isolated changes and subsets,
then verifies the kept entries. It has no port for mutating an external queue.
See [queue recovery](sdlc/merge-queue-recovery.md).

## Crate boundaries

### Domain (pure, no I/O)

| Crate | Responsibility |
|-------|---------------|
| `faultline-codes` | Shared diagnostic and ambiguity vocabulary — `ObservationClass`, `ProbeKind`, `AmbiguityReason`, `OperatorCode` enums. No business logic. |
| `faultline-types` | Pure value objects (`CommitId`, `RevisionSequence`, `ProbeObservation`, `AnalysisReport`, `FlakePolicy`, `FlakeSignal`, `ReproductionCapsule`, `RunComparison`, `SuspectEntry`), error types, serialization contracts, `compare_runs` pure function, and `to_shell_script` capsule generation. The canonical data model for the entire system. |
| `faultline-localization` | Regression-window search engine. Drives binary narrowing over a `RevisionSequence` using recorded observations. Produces `FirstBad`, `SuspectWindow`, or `Inconclusive` outcomes. Supports flake-aware probing via `FlakePolicy` with confidence degradation for unstable observations. |
| `faultline-surface` | Ranked suspect surface analysis. Groups changed files into subsystem buckets, assigns surface kinds, and ranks paths by investigation priority with execution-surface weighting, rename/delete scoring, and optional owner hints. |

### Ports (trait definitions)

| Crate | Responsibility |
|-------|---------------|
| `faultline-ports` | Five outbound port traits include `HistoryPort` (linearize history, compute diffs, parse CODEOWNERS, derive blame-frequency owner hints), `CheckoutPort` (create/destroy worktrees), `ProbePort` (run predicates), `RunStorePort` (persist observations and reports) and `QueueIntegrationPort` (materialize queues and resolve commit trees). |

### Adapters (infrastructure — six total)

| Crate | Responsibility |
|-------|---------------|
| `faultline-git` | Implements `HistoryPort` (including CODEOWNERS parsing and blame-frequency owner hints), `CheckoutPort` and `QueueIntegrationPort` by shelling out to the system `git` binary. Holds a separate filesystem lease for each disposable linked worktree under `.faultline/scratch/`. Startup reclaims only expired, unlocked worktrees with matching ownership records beside the checkout and inside its Git registration. Failed Git removal leaves the checkout for repair. Git history, checkout and default probe commands disable replacement objects so a local replacement ref cannot substitute different content for the recorded ID. |
| `faultline-probe-exec` | Implements `ProbePort`. Spawns the operator's predicate command, captures stdout/stderr, enforces timeouts, classifies exit codes. |
| `faultline-store` | Implements `RunStorePort`. Filesystem-backed persistence under `.faultline/runs/{fingerprint}/` with `request.json`, `observations.json`, and `report.json`. An exclusive local lock on `{fingerprint}.lock` beside the directory survives `--fresh`. Before a mutation or re-entry, the held file must still match the sibling lock at that path. Only the latest `RunHandle` and its clones can write. Its process-local `lease` is omitted from serialized data. The PID inside the directory is diagnostic only. The v2 fingerprint separates new probes from 0.1.0 observations that could reflect sparse checkouts or checkout hooks. Old run directories remain readable by path. A first run after upgrade starts cold. |
| `faultline-render` | Writes `analysis.json` (canonical JSON artifact), `index.html` (self-contained HTML report with ranked suspect surface), and Markdown dossier from an `AnalysisReport`. |
| `faultline-sarif` | SARIF v2.1.0 export adapter. Converts an `AnalysisReport` into SARIF JSON for integration with code scanning tools. |
| `faultline-junit` | JUnit XML export adapter. Converts an `AnalysisReport` into JUnit XML for CI system integration. |

### Shared infrastructure helper

| Crate | Responsibility |
|-------|---------------|
| `faultline-loader` | Report file resolution and loading. Implements the shared `Report_Locator` logic used by both `faultline-rs` and `xtask` to locate and deserialize an `AnalysisReport` from either a directory path or a direct file path. Not a port adapter — a convenience helper at the same dependency tier as adapters, depended on only by entry-point crates (CLI, xtask). |

### Application

| Crate | Responsibility |
|-------|---------------|
| `faultline-app` | Use-case orchestration. Wires port implementations, drives the localization loop (linearize → validate boundaries → binary narrow → produce report) with flake retry support, generates reproduction capsules, populates ranked suspect surface, and enforces policy (max probes, boundary validation). |
| `faultline-queue` | Uses `FaultlineApp` to search queue prefixes. Requires evidence of failed-tree fidelity for recovery, accounts for reused checks and fresh executions, and validates proposed partitions. |

### Entry point

| Crate | Responsibility |
|-------|---------------|
| `faultline-rs` | Parses the request, wires adapters and runs localization or `queue diagnose` and `queue verify`. Report tools include `reproduce`, `diff-runs`, `inspect-run`, `export-markdown` and `bundle`. See [exit codes](book/src/reference/exit-codes.md). |

### Testing utility

| Crate | Responsibility |
|-------|---------------|
| `faultline-fixtures` | Testing utility crate (not an infrastructure adapter). Provides fixture builders for BDD-style test scenarios, `RevisionSequenceBuilder` for constructing synthetic revision sequences without real Git repos, arbitrary generators (`proptest` strategies) for all domain types, and a secret-pattern fixture corpus for redaction testing. Used as a `dev-dependency` by other crates. |
| `faultline-qual` | Private integration tests drive real Git histories, queue reconstructions and subprocesses through the application and adapters. |
| `xtask` | Private tooling for tests, policy, exports, schema checks and release gates. |

## Two-tier artifact model

History searches separate internal persistence from shareable output.

| Tier | File | Location | Purpose |
|------|------|----------|---------|
| **Internal** | `report.json` (Report_JSON) | `.faultline/runs/{fingerprint}/` | Full-fidelity `AnalysisReport` serialization for local persistence and reproducibility. Written by `faultline-store` via `RunStorePort`. Always unredacted. |
| **Shareable** | `analysis.json` (Analysis_JSON) | User-specified output directory | `AnalysisReport` serialization intended for distribution outside the local machine. Written by `faultline-render`. Redacted by default. |

Additional shareable artifacts produced at render/export time: `index.html`, `dossier.md`, SARIF output, JUnit XML output.

Queue commands write a recovery report or verification artifact to the
requested path. The CLI applies redaction to report copies after computing
evidence identity. Preserve the original manifest securely for verification.
See the [artifact contracts](book/src/reference/artifact-schema.md).

### Redaction boundary

> **Run_Store contents are always unredacted. Shareable_Artifacts are redacted projections produced at render/export time.**

The `AnalysisReport` in memory and in the Run_Store is always the full-truth, unredacted representation. Redaction is never a mutation of stored data — it is a projection applied at serialization boundaries (renderer, export adapters, shell script generation). This ensures:

- Local reproducibility is never degraded by redaction
- The same stored report can be re-rendered under different policies
- Redaction is deterministic and idempotent

## Report loading strategy

All CLI subcommands and xtask export commands that need to load a previously-generated report delegate to the shared `Report_Locator` implemented in `faultline-loader`. This eliminates duplicated loading logic and ensures consistent behavior across all entry points.

### Historical context

Before unification, CLI commands loaded `report.json` (internal tier) while xtask export commands loaded `analysis.json` (shareable tier). The shared Report_Locator resolves this divergence with deterministic precedence: when given a directory, it prefers `report.json` (full-fidelity) and falls back to `analysis.json`. When given a direct file path, it loads that file regardless of name.

### Report loading table

| Command | Report Resolution |
|---------|-------------------|
| `faultline-rs` (localize) | Generates the history report. |
| `faultline-rs queue diagnose` | Reads the queue manifest and writes a recovery report. |
| `faultline-rs queue verify` | Reads the current manifest and a plan or recovery report, then writes a verification artifact. |
| `faultline-rs reproduce` | Shared Report_Locator |
| `faultline-rs export-markdown` | Shared Report_Locator |
| `faultline-rs diff-runs` | Shared Report_Locator (direct file) |
| `faultline-rs inspect-run` | Direct directory walk |
| `faultline-rs bundle` | Shared Report_Locator |
| `cargo xtask export-markdown` | Shared Report_Locator |
| `cargo xtask export-sarif` | Shared Report_Locator |
| `cargo xtask export-junit` | Shared Report_Locator |

All commands using the shared Report_Locator emit diagnostic messages to stderr (never stdout) to avoid corrupting piped output streams.

## Bounded contexts

### Localization
Pure domain model over:
- ordered revision sequence
- observations (pass, fail, skip, indeterminate)
- search policy (max probes, edge refine threshold)
- outcome semantics (FirstBad, SuspectWindow, Inconclusive)

### Surface
Ranked suspect surface analysis of the change surface between regression boundary commits.
Scoring by investigation priority with execution-surface weighting, rename/delete scoring, and owner hints.
No AST, no semantic ownership model.

### Application
Use-case orchestration. Owns lifecycle and policy enforcement, but not localization semantics.

### Infrastructure
Git history, checkout creation, probe execution, persistence, and artifact rendering.

## Dependency direction

- Adapters depend inward on ports and types
- Application depends on ports + domain
- Domain depends only on pure shared types / codes
- No domain crate imports infrastructure
