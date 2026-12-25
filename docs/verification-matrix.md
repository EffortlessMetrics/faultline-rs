# Verification Matrix

This matrix maps each workspace crate to its applicable verification techniques. Techniques are assigned by crate tier following the hexagonal architecture.

## Verification Techniques by Crate

| Crate | Tier | Property | BDD/Unit | Golden | Fuzz | Mutation | Smoke |
|-------|------|----------|----------|--------|------|----------|-------|
| `faultline-codes` | domain | ✓ (via types) | ✓ (via types) | — | — | — | — |
| `faultline-types` | domain | ✓ | ✓ | — | ✓ | — | — |
| `faultline-localization` | domain | ✓ | ✓ | — | — | ✓ | — |
| `faultline-surface` | domain | ✓ | ✓ | — | — | ✓ | — |
| `faultline-ports` | ports | — | — | — | — | — | — |
| `faultline-app` | app | ✓ | ✓ | — | — | ✓ | — |
| `faultline-git` | adapter | ✓ | ✓ | — | — | ✓ | — |
| `faultline-probe-exec` | adapter | ✓ | ✓ | — | — | ✓ | — |
| `faultline-store` | adapter | ✓ | ✓ | — | — | ✓ | — |
| `faultline-render` | adapter | ✓ | ✓ | ✓ | — | ✓ | — |
| `faultline-rs` | entry | ✓ | ✓ | ✓ | — | — | ✓ |
| `faultline-loader` | infrastructure | ✓ | ✓ | — | — | — | — |
| `faultline-fixtures` | testing | ✓ | ✓ | — | — | — | — |
| `faultline-qual` | testing | — | ✓ | — | — | — | — |
| `faultline-queue` | app-helper | - | ✓ (via qualification and CLI) | - | - | - | - |
| `faultline-sarif` | adapter | ✓ | ✓ | — | ✓ | ✓ | — |
| `faultline-junit` | adapter | ✓ | ✓ | — | ✓ | ✓ | — |
| `xtask` | tooling | ✓ | ✓ | — | — | — | — |

## Technique Definitions

- **Property**: `proptest`-based tests that verify invariants across many randomly generated inputs. Minimum 100 cases per property.
- **BDD/Unit**: `#[test]` functions that verify specific examples, edge cases, and integration flows.
- **Golden**: `insta` snapshot tests that capture expected artifact output for regression detection. Only `faultline-render` (JSON and HTML reports) and `faultline-rs` (`--help`) have snapshots.
- **Fuzz**: `cargo-fuzz` targets that exercise deserialization and export paths with arbitrary input. The Fuzz column marks crates whose shipped code a target calls.
- **Mutation**: `cargo-mutants` runs that verify the test suite detects meaningful code changes.
- **Smoke**: End-to-end tests that build the CLI binary and run it against a real Git repository.

## Property Test Configuration

- Minimum iteration count: **100 cases** per property
- Framework: `proptest` with `ProptestConfig { cases: 100, .. ProptestConfig::default() }`
- All domain property tests run against pure logic with no I/O
- Adapter property tests may use `tempfile` for filesystem isolation

## Mutation Testing Budget

| Target | Scope | Command |
|--------|-------|---------|
| `faultline-localization` | Core narrowing logic + outcome classification | `cargo xtask mutants --crate faultline-localization` |
| `faultline-app` | Orchestration loop + boundary validation + flake retry + capsule generation | `cargo xtask mutants --crate faultline-app` |
| `faultline-git` | CODEOWNERS parsing + blame frequency + diff output handling | `cargo xtask mutants --crate faultline-git` |
| `faultline-probe-exec` | Predicate execution + timeout enforcement + exit code classification | `cargo xtask mutants --crate faultline-probe-exec` |
| `faultline-store` | Atomic writes + lock files + observation persistence | `cargo xtask mutants --crate faultline-store` |
| `faultline-render` | HTML/JSON/Markdown rendering + suspect surface display + HTML escaping | `cargo xtask mutants --crate faultline-render` |
| `faultline-sarif` | SARIF v2.1.0 export + suspect surface locations | `cargo xtask mutants --crate faultline-sarif` |
| `faultline-junit` | JUnit XML export + suspect surface in system-out | `cargo xtask mutants --crate faultline-junit` |
| `faultline-surface` | Suspect surface ranking + scoring + owner hint mapping | `cargo xtask mutants --crate faultline-surface` |

`cargo xtask mutants` runs all of these surfaces by passing `mutants.toml` with `--config`; `cargo-mutants` does not find that file on its own. `--crate <name>` mutates one whole crate without the config file. Mutation testing is part of the `ci-extended` tier, which is started manually.

## Fuzz Testing Budget

| Target | Scope | Default Duration |
|--------|-------|-----------------|
| `fuzz_analysis_report` | `AnalysisReport` JSON deserialization | 60 seconds |
| `fuzz_git_diff_parse` | Standalone model of line-based `git diff --name-status` parsing; does not call `faultline-git` | 60 seconds |
| `fuzz_store_json` | Deserialization of malformed `observations.json` content into the `faultline-types` observation type; does not call `faultline-store` | 60 seconds |
| `fuzz_html_escape` | Standalone model of HTML escaping; does not call `faultline-render` | 60 seconds |
| `fuzz_cli_args` | Standalone model of argument splitting; does not call `faultline-rs` or clap | 60 seconds |
| `fuzz_sarif_export` | SARIF serialization with arbitrary `AnalysisReport` JSON | 60 seconds |
| `fuzz_junit_export` | JUnit serialization with arbitrary `AnalysisReport` JSON | 60 seconds |

`cargo xtask fuzz --duration <seconds>` runs only `fuzz_analysis_report`. Run the other targets with `cargo fuzz run <target> -- -max_total_time=<seconds>`. Fuzzing is a manual tool for local exploration; no CI workflow runs it.

## CI Tiers

| Tier | Trigger | Techniques | Target Time |
|------|---------|------------|-------------|
| `ci-fast` | Every push | fmt + clippy + policy gates + tests, excluding `xtask`'s own | < 5 minutes |
| `ci-full` | Pull requests | fmt + clippy + policy gates + full test suite with snapshot detection (`cargo insta test`) + JSON Schema drift detection + scenario atlas check | < 10 minutes |
| `ci-extended` | Manual only | supply-chain checks (`cargo-deny`, `cargo-audit`, `cargo-semver-checks`) + mutation testing | Variable |

Pushes to `main` and `release/**` and the release tags also run the Release Check workflow, which includes the supply-chain checks but no mutation testing. The hosted workflows run on Linux only.
