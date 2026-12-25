# AGENTS.md — faultline-rs Contributor & Agent Onboarding

This is the primary entry point for agents and new contributors working in the faultline-rs repository. Read this first, then follow links to deeper documents as needed.

## Purpose and Mission

faultline-rs is a local-first regression archaeologist for Git repositories. Given a known-good commit, a known-bad commit, and a predicate (test/build command), it narrows the regression window and produces portable artifacts showing where to start investigating.

Core promise: walk history safely, run the operator's trusted predicate at candidate revisions, emit JSON + HTML artifacts explaining the narrowest credible regression window.

Design principles: honest over impressive, predicate-native, local-first, artifact-first, narrow core with thick edges.

See [docs/mission-and-vision.md](docs/mission-and-vision.md) for the full mission statement and [docs/non-goals.md](docs/non-goals.md) for what faultline-rs is not.

## Architecture Overview

faultline-rs follows a hexagonal (ports-and-adapters) architecture:

```text
faultline-rs (entry)
    ↓
faultline-app (orchestration)
    ↓                         ↓
  Domain                    Ports → Adapters
  ├─ faultline-codes          faultline-ports
  ├─ faultline-types            ├─ faultline-git
  ├─ faultline-localization     ├─ faultline-probe-exec
  └─ faultline-surface          ├─ faultline-store
                                ├─ faultline-render
                                ├─ faultline-sarif
                                └─ faultline-junit

Merge queues: faultline-queue (controller above faultline-app, used by faultline-rs)
Shared helper: faultline-loader (report loading for faultline-rs and xtask)
Testing: faultline-fixtures, faultline-qual
Tooling: xtask
```

Key invariant: domain logic lives in pure crates with no I/O. All infrastructure concerns are pushed to adapter crates behind port traits.

Full details: [docs/architecture.md](docs/architecture.md)

## Crate Map

Every workspace crate with its tier, dependencies, verification techniques, and responsibility is documented in the crate map.

See: [docs/crate-map.md](docs/crate-map.md)

Dependency direction rules:
- Adapters depend inward on ports and types
- Application depends on ports + domain
- Domain depends only on `faultline-codes` and `faultline-types`
- No domain crate imports infrastructure

## Scenario Atlas

Every test in the workspace is cataloged in a flat index with its problem statement, fixture, crate, artifact, invariant, and cross-references.

- Scenario index: [docs/scenarios/scenario_index.md](docs/scenarios/scenario_index.md)
- Behavior map (five-way cross-reference): [docs/scenarios/behavior_map.md](docs/scenarios/behavior_map.md)

When you add a test, you must add a corresponding entry to the scenario index. CI enforces this.

## Command Surface

All repo operations are available through `cargo xtask` subcommands, with ergonomic `just` aliases in the [Justfile](Justfile).

### CI Tiers

| Tier | Command | Just Alias | Trigger | Scope |
|------|---------|------------|---------|-------|
| Fast | `cargo xtask ci-fast` | `just ci` | Every push | fmt + clippy + policy gates + tests (except `xtask`'s own) |
| Full | `cargo xtask ci-full` | `just ci-full` | Pull requests | Same static gates + full test suite with snapshot check + schema check + scenario atlas check |
| Extended | `cargo xtask mutants` / `cargo xtask release-check` | `just mutants` / `just release-check` | Manual only | supply-chain + mutation |

Pushes to `main` and `release/**` and the release tags run the separate Release
Check workflow (`.github/workflows/release.yml`), which includes
`cargo xtask release-check` but no mutation testing. No workflow runs fuzzing.
`cargo xtask ci-full` needs `cargo-insta` installed.

### All Xtask Commands

| Command | Purpose |
|---------|---------|
| `cargo xtask ci-fast` | Run fmt + clippy + policy gates + tests, excluding `xtask`'s own (fast CI tier) |
| `cargo xtask ci-full` | Run the same static gates, the full test suite once through `cargo insta test`, then the schema and scenario checks (full CI tier) |
| `cargo xtask smoke` | Build CLI and run against fixture repo |
| `cargo xtask golden` | Run and update golden/snapshot tests |
| `cargo xtask mutants` | Run cargo-mutants on the surfaces in `mutants.toml` (`--crate <name>` for one crate) |
| `cargo xtask fuzz --duration <secs>` | Run the `fuzz_analysis_report` target (default 60s); run other targets with `cargo fuzz run <target>` |
| `cargo xtask docs-check` | Build docs and check links |
| `cargo xtask release-check` | Run cargo-deny + cargo-audit + cargo-semver-checks |
| `cargo xtask release-compat` | Run only the cargo-semver-checks step (pull-request CI runs this) |
| `cargo xtask generate-schema` | Regenerate the analysis report and queue JSON Schemas |
| `cargo xtask check-scenarios` | Compare the scenario index with the workspace tests |
| `cargo xtask export-markdown` / `export-sarif` / `export-junit` | Export a finished run (`--run-dir`, optional `--output`) |
| `cargo xtask scaffold crate <name> --tier <tier>` | Scaffold a new crate |
| `cargo xtask scaffold adr <title>` | Scaffold a new ADR |
| `cargo xtask scaffold scenario <name> --crate <crate>` | Scaffold a new test scenario |
| `cargo xtask scaffold doc <title> --section <section>` | Scaffold a new doc page |
| `cargo xtask check-lint-policy` | Verify workspace lint posture against `policy/clippy-lints.toml` |
| `cargo xtask check-no-panic-family` | Match panic-family findings against `policy/no-panic-allowlist.toml` |
| `cargo xtask check-file-policy` | Match non-Rust files against `policy/non-rust-allowlist.toml` |
| `cargo xtask no-panic propose` | Emit a proposed allowlist TOML for human review |
| `cargo xtask no-panic baseline` | Emit a per-file, per-family baseline TOML for human review |
| `cargo xtask policy-report` | Run every policy gate and write a roll-up report |
| `cargo xtask badges`, `ripr-pr`, `ripr-review-comments`, `ripr-pr-summary`, `ripr-annotations`, `impacted-evidence` | RIPR badge and pull-request evidence; see [docs/VERIFICATION.md](docs/VERIFICATION.md) |

The policy stack is documented in [docs/CLIPPY_POLICY.md](docs/CLIPPY_POLICY.md), [docs/NO_PANIC_POLICY.md](docs/NO_PANIC_POLICY.md), and [docs/FILE_POLICY.md](docs/FILE_POLICY.md). Source-of-truth policy files live under [policy/](policy/).

Local tool versions are configured in [.mise.toml](.mise.toml); the workflow
linter release is pinned in [.github/workflows/ci.yml](.github/workflows/ci.yml).

After editing GitHub Actions workflows, run the pinned workflow-semantic check
from the repository root:

```sh
uvx --from jactionlint==2.5.0 jactionlint --config-file .github/jactionlint.yaml --profile correctness --no-online --shellcheck= --pyflakes=
```

CI Fast runs the same jactionlint version and repository config before Rust setup. See
[docs/ci/fast-full.md](docs/ci/fast-full.md) for the scope and local uv usage;
YAML parsing alone does not replace this check.

## Artifact Contracts

faultline-rs produces machine-readable artifacts with versioned contracts:

### JSON Schema

The `AnalysisReport` structure has a JSON Schema at `schemas/analysis-report.schema.json`, auto-generated from Rust types via `schemars`. The queue request, recovery report, and verification artifacts have schemas in the same directory. CI detects schema drift — if you change `AnalysisReport` or its transitive types, regenerate the schema:

```bash
cargo xtask generate-schema
```

### Golden Tests

Snapshot tests (via `insta`) guard artifact stability:
- `analysis.json` output — in `faultline-render`
- `index.html` output — in `faultline-render`
- CLI `--help` text — in `faultline-rs`

When a golden test fails, review and accept changes:

```bash
cargo insta review
```

### Export Adapters

- SARIF v2.1.0 export: `faultline-sarif` crate (`to_sarif(&report, &RedactionPolicy::default_safe())`)
- JUnit XML export: `faultline-junit` crate (`to_junit_xml(&report, &RedactionPolicy::default_safe())`)

## Escalation Rules

1. Property test failures require human review. Do not suppress, skip, or weaken a failing property test without maintainer approval. See the Human Review Gate pattern in [docs/patterns/catalog.md](docs/patterns/catalog.md).
2. Schema-breaking changes require a `schema_version` bump in `AnalysisReport` and regeneration of `schemas/analysis-report.schema.json`.
3. Breaking public API changes require `cargo semver-checks` to pass or an explicit version bump with maintainer sign-off. See [RELEASE.md](RELEASE.md).
4. Supply-chain issues flagged by `cargo deny` or `cargo audit` must be resolved before merge. See [MAINTAINERS.md](MAINTAINERS.md) for the escalation path.

## Examples of Good Changes

### Adding a property test

1. Write the `proptest!` test in the appropriate crate (domain crates for pure logic, adapter crates for boundary behavior).
2. Use `ProptestConfig { cases: 100, .. }` minimum.
3. Add an entry to [docs/scenarios/scenario_index.md](docs/scenarios/scenario_index.md).
4. Run `cargo xtask ci-fast` and `cargo xtask check-scenarios` to verify.

### Updating a golden artifact

1. Make your code change.
2. Run `cargo test` — the golden test will fail showing the diff.
3. Run `cargo insta review` to inspect and accept the new snapshot.
4. Commit the updated `.snap` file alongside your code change.

### Adding a fixture scenario

1. Use `faultline-fixtures` builders (`RevisionSequenceBuilder`, etc.) to construct test data.
2. Write the test in the target crate's `tests/` directory or inline `#[cfg(test)]` module.
3. Add an entry to [docs/scenarios/scenario_index.md](docs/scenarios/scenario_index.md).
4. Update [docs/scenarios/behavior_map.md](docs/scenarios/behavior_map.md) if the scenario maps to a requirement.

### Making a breaking type change with schema version bump

1. Update the type in `faultline-types`. For an `AnalysisReport` field, also update the private `RecordedReport` struct that reads the JSON; see [docs/handbook/bumping-schema-version.md](docs/handbook/bumping-schema-version.md).
2. Bump `schema_version` in `AnalysisReport`.
3. Run `cargo xtask generate-schema` to regenerate the JSON Schema.
4. Run `cargo insta review` to accept updated golden snapshots.
5. Update export adapters (`faultline-sarif`, `faultline-junit`) if the change affects serialized output.
6. Run `cargo xtask ci-full` to verify all contracts pass.

### Adding a new crate

1. Run `cargo xtask scaffold crate faultline-<name> --tier <domain|adapter|app>`.
2. Implement the crate's logic.
3. Add the crate to [docs/crate-map.md](docs/crate-map.md) and [docs/verification-matrix.md](docs/verification-matrix.md).
4. Add tests and corresponding entries to the scenario atlas.
5. Run `cargo xtask ci-fast` to verify workspace compilation.

## Cross-References

| Document | Location | Purpose |
|----------|----------|---------|
| Testing guide | [TESTING.md](TESTING.md) | Verification matrix, CI tiers, how-to guides |
| Release process | [RELEASE.md](RELEASE.md) | Version bumps, changelog, tag creation |
| Maintainers | [MAINTAINERS.md](MAINTAINERS.md) | Code ownership, review gates, escalation |
| Crate Map | [docs/crate-map.md](docs/crate-map.md) | Every crate with tier, deps, responsibility |
| Scenario Atlas | [docs/scenarios/scenario_index.md](docs/scenarios/scenario_index.md) | Every test indexed by behavior |
| Behavior Map | [docs/scenarios/behavior_map.md](docs/scenarios/behavior_map.md) | Requirement → test → fixture → artifact |
| Pattern Catalog | [docs/patterns/catalog.md](docs/patterns/catalog.md) | 10 named patterns governing the repo |
| Verification Matrix | [docs/verification-matrix.md](docs/verification-matrix.md) | Per-crate verification techniques |
| Operational Qualification | [docs/sdlc/operational-qualification.md](docs/sdlc/operational-qualification.md) | Merge-queue scenarios, platforms, status, and known limits |
| Architecture | [docs/architecture.md](docs/architecture.md) | Hexagonal architecture and crate boundaries |
| Architecture Handbook | [docs/handbook/README.md](docs/handbook/README.md) | Entry point for architecture understanding |
