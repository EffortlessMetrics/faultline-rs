# Crate Map

Every workspace crate with its tier, direct dependencies, applicable verification techniques, and one-sentence responsibility.

## Overview

```text
faultline-rs (entry: +reproduce, +diff-runs, +export-markdown, +inspect-run, +bundle, +queue, --retries, --stability-threshold, --markdown)
    ↓
faultline-app (app: +flake retry loop, +capsule emit, +suspect surface wiring)
    ↓                         ↓
  Domain                    Ports → Adapters
  ├─ faultline-codes          faultline-ports (+codeowners_for_paths, +blame_frequency)
  ├─ faultline-types            ├─ faultline-git (+CODEOWNERS parser, +blame frequency)
  │   (+FlakePolicy,           ├─ faultline-probe-exec
  │    +FlakeSignal,           ├─ faultline-store
  │    +ReproductionCapsule,   ├─ faultline-render (+markdown dossier, +suspect surface)
  │    +RunComparison,         ├─ faultline-sarif (+suspect surface locations)
  │    +SuspectEntry)          └─ faultline-junit (+suspect surface in system-out)
  ├─ faultline-localization
  │   (+FlakePolicy awareness, +confidence degradation)
  └─ faultline-surface
      (+rank_suspect_surface, +SuspectEntry scoring)

Merge queues: faultline-queue (controller above faultline-app, exposed by faultline-rs queue)

Shared helper: faultline-loader (report loading for faultline-rs and xtask)

Testing: faultline-fixtures (+arb generators, linear queue fixtures, and real Git merge-queue PR fixtures)
Testing: faultline-qual (operational qualification suite driving live localizations)
Tooling: xtask (+smoke, +docs-check, +check-scenarios, +export-*)
```

## Crate Table

| Crate | Tier | Dependencies | Verification | Responsibility |
|-------|------|-------------|--------------|----------------|
| `faultline-codes` | domain | `serde`, `schemars` | property (via types), unit | Shared diagnostic vocabulary — `ObservationClass`, `ProbeKind`, `AmbiguityReason`, `OperatorCode` enums. |
| `faultline-types` | domain | `faultline-codes`, `serde`, `serde_json`, `schemars`, `regex`, `thiserror` | property, unit, fuzz | Pure value objects (`CommitId`, `RevisionSequence`, `ProbeObservation`, `AnalysisReport`, `FlakePolicy`, `FlakeSignal`, `ReproductionCapsule`, `RunComparison`, `SuspectEntry`), error types, serialization contracts, `compare_runs` pure function, and `to_shell_script` capsule generation. |
| `faultline-localization` | domain | `faultline-codes`, `faultline-types` | property, unit, mutation | Regression-window search engine — binary narrowing over a `RevisionSequence` using recorded observations, producing `FirstBad`, `SuspectWindow`, or `Inconclusive` outcomes. Supports flake-aware probing via `FlakePolicy` with confidence degradation for unstable observations. |
| `faultline-surface` | domain | `faultline-types` | property, unit, mutation | Ranked suspect surface — groups changed files into subsystem buckets, assigns surface kinds, and ranks paths by investigation priority with execution-surface weighting, rename/delete scoring, and optional owner hints via `rank_suspect_surface`. |
| `faultline-ports` | ports | `faultline-types` | — | Five outbound hexagonal port traits: `HistoryPort` (including `codeowners_for_paths`, `blame_frequency`, and `resolved_repo_root`), `CheckoutPort`, `ProbePort`, `RunStorePort`, `QueueIntegrationPort`. |
| `faultline-app` | app | `faultline-ports`, `faultline-localization`, `faultline-surface`, `faultline-types`, `faultline-codes` | property, integration, mutation | Use-case orchestration — wires port implementations, drives the localization loop with flake retry support, generates reproduction capsules, populates ranked suspect surface, and enforces policy (max probes, boundary validation). |
| `faultline-git` | adapter | `faultline-ports`, `faultline-types` | property, BDD/unit, mutation | Git CLI adapter — implements `HistoryPort` (including CODEOWNERS parsing and blame-frequency owner hints), `CheckoutPort`, and `QueueIntegrationPort` by shelling out to the system `git` binary with disposable linked worktrees. |
| `faultline-probe-exec` | adapter | `faultline-ports`, `faultline-types`, `faultline-codes` | property, BDD/unit, mutation | Process execution adapter — implements `ProbePort`, spawns the operator's predicate command, captures output, enforces timeouts, classifies exit codes. Linux with nonterminal stdin runs the probe in an owned process group and kills that group; `setsid` escapees are out of reach. Foreground execution (including Linux with terminal stdin) and other Unix targets signal only the direct child. Windows contains the probe in a kill-on-close Job Object (bounded `taskkill` fallback). All kill/wait paths are bounded and the post-exit drain shares one grace period across both streams. |
| `faultline-store` | adapter | `faultline-ports`, `faultline-types`, `serde`, `serde_json` | property, BDD/unit, mutation | Filesystem-backed run persistence — implements `RunStorePort` with atomic writes, operating-system run locks, and per-commit probe log storage. |
| `faultline-render` | adapter | `faultline-types`, `faultline-codes`, `serde_json` | property, unit, golden, mutation | JSON + HTML + Markdown artifact writers — produces `analysis.json`, self-contained `index.html`, and Markdown dossier from an `AnalysisReport`. Renders ranked suspect surface with owner hints in all output formats. |
| `faultline-rs` | entry | `faultline-app`, `faultline-git`, `faultline-probe-exec`, `faultline-queue`, `faultline-store`, `faultline-render`, `faultline-loader`, `faultline-sarif`, `faultline-junit`, `faultline-types`, `faultline-codes`, `clap`, `serde`, `serde_json`, `flate2`, `tar`, `tempfile`, `libc` (Linux) | property, unit, golden, smoke | Operator-facing CLI - parses arguments (including `--retries`, `--stability-threshold`, `--markdown`), constructs adapters, invokes `FaultlineApp::localize`, renders artifacts, prints summary. Subcommands: `reproduce`, `diff-runs`, `export-markdown`, `inspect-run`, `bundle`, `queue diagnose`, `queue verify`. |
| `faultline-loader` | adapter-helper | `faultline-types`, `serde_json` | property, unit | Shared report loading — resolves and validates `analysis.json`/`report.json` files for the CLI and xtask. |
| `faultline-fixtures` | testing | `faultline-types`, `faultline-codes`, `proptest`, `anyhow`, `tempfile` | property, unit | Fixture builders for BDD-style test scenarios — `RevisionSequenceBuilder` and `GitRepoBuilder` for constructing synthetic test data. Arbitrary generators for all new types (`SuspectEntry`, `FlakeSignal`, `FlakePolicy`, `ReproductionCapsule`, `RunComparison`). Queue fixtures with known ground truth for operational qualification. Private, never published. |
| `faultline-qual` | testing | `faultline-app`, `faultline-ports`, `faultline-git`, `faultline-probe-exec`, `faultline-store`, `faultline-types`, `faultline-codes`, `tempfile`; tests also use `faultline-fixtures`, `faultline-localization`, `faultline-queue` | integration | Operational qualification suite — drives live `localize` runs against deterministic fixture queues and asserts verdicts, probe budgets, and timing. Private harness, never published. |
| `faultline-queue` | app-helper | `faultline-app`, `faultline-ports`, `faultline-types`, `faultline-codes`, `schemars`, `serde`, `serde_json` | integration (via `faultline-qual` and CLI) | Merge-queue diagnosis, recovery-plan, and verification controller - validates reproduction fidelity and failure signatures, reuses identity-checked CI evidence with explicit accounting, evaluates baseline/head per check, localizes failing prefixes, isolates reconstructed changes, runs bounded delta debugging for interaction subsets, continues residual diagnosis for multiple faults, proposes recovery plans, and verifies reconstructed queues with stale-evidence and budget guards. Part of the `0.1.0` public package set; exposed by `faultline-rs queue`. |
| `faultline-sarif` | adapter | `faultline-types`, `serde`, `serde_json` | property, unit, fuzz, mutation | SARIF v2.1.0 export adapter — converts an `AnalysisReport` (including suspect surface locations) into a SARIF document for GitHub Code Scanning and other SARIF-compatible tools. |
| `faultline-junit` | adapter | `faultline-types`, `quick-xml` | property, unit, fuzz, mutation | JUnit XML export adapter — converts an `AnalysisReport` (including suspect surface in system-out) into JUnit XML for CI dashboards. |
| `xtask` | tooling | `faultline-types`, `faultline-loader`, `faultline-queue`, `faultline-render`, `faultline-sarif`, `faultline-junit`, `schemars`, `serde`, `serde_json`, `toml`, `regex`, `glob`, `walkdir`, `tempfile`, `clap`, `anyhow` | property, unit | Repo operations binary — provides `cargo xtask` subcommands for CI, golden tests, schema generation, mutation testing, fuzzing, docs checking, release checks, scaffolding, smoke testing, scenario checking, and export commands (`export-markdown`, `export-sarif`, `export-junit`). |

## Dependency Direction

- Adapters depend inward on ports and types
- Application depends on ports + domain
- `faultline-queue` depends on the application crate, ports, types, and codes, never on adapters
- Domain depends only on `faultline-codes` and `faultline-types`
- No domain crate imports infrastructure
- Export adapters (`faultline-sarif`, `faultline-junit`) depend only on `faultline-types`
- `xtask` depends on `faultline-types` and `faultline-queue` for schema generation

See also: [Architecture](architecture.md), [Verification Matrix](verification-matrix.md)
