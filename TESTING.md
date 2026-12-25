# TESTING.md — faultline-rs Verification Guide

This document explains how to test the faultline-rs codebase: which techniques apply to which crates, how to run each CI tier locally, and how to add new tests.

See [AGENTS.md](AGENTS.md) for the repo overview and [MAINTAINERS.md](MAINTAINERS.md) for review expectations.

## Verification Matrix by Crate Tier

Each crate tier has specific verification techniques assigned. The full matrix is at [docs/verification-matrix.md](docs/verification-matrix.md).

### Domain Crates (pure logic, no I/O)

| Crate | Property | Unit | Fuzz | Mutation |
|-------|----------|------|------|----------|
| `faultline-codes` | ✓ (via types) | ✓ (via types) | — | — |
| `faultline-types` | ✓ | ✓ | ✓ | — |
| `faultline-localization` | ✓ | ✓ | — | ✓ |
| `faultline-surface` | ✓ | ✓ | — | ✓ |

Domain property tests run against pure logic with no I/O. Minimum 100 cases per property.

### Adapter Crates (infrastructure boundaries)

| Crate | Property | Unit | Golden | Fuzz | Mutation |
|-------|----------|------|--------|------|----------|
| `faultline-git` | ✓ | ✓ | — | — | ✓ |
| `faultline-probe-exec` | ✓ | ✓ | — | — | ✓ |
| `faultline-store` | ✓ | ✓ | — | — | ✓ |
| `faultline-render` | ✓ | ✓ | ✓ | — | ✓ |
| `faultline-sarif` | ✓ | ✓ | — | ✓ | ✓ |
| `faultline-junit` | ✓ | ✓ | — | ✓ | ✓ |

Adapter property tests may use `tempfile` for filesystem isolation.

### App, Entry, Testing, and Tooling Crates

| Crate | Property | Unit | Golden | Mutation | Smoke |
|-------|----------|------|--------|----------|-------|
| `faultline-app` | ✓ | ✓ | — | ✓ | — |
| `faultline-queue` | — | ✓ (via `faultline-qual` and CLI tests) | — | — | — |
| `faultline-rs` | ✓ | ✓ | ✓ | — | ✓ |
| `faultline-loader` | ✓ | ✓ | — | — | — |
| `faultline-fixtures` | ✓ | ✓ | — | — | — |
| `faultline-qual` | — | ✓ (live qualification runs) | — | — | — |
| `xtask` | ✓ | ✓ | — | — | — |

## Running CI Tiers Locally

### ci-fast (every push)

Runs the formatting check, linting, the policy gates, and the test suite:

```bash
cargo xtask ci-fast
# or
just ci
```

Checks, in order, stopping on first failure:
1. `cargo fmt --check`
2. `cargo clippy --workspace`. Deny-level lints fail the build. Warn-level lints, including the panic family, are staged and do not; `check-no-panic-family` is the blocking gate for panic-family calls.
3. `cargo xtask check-lint-policy` — workspace lint posture vs. `policy/clippy-lints.toml`
4. `cargo xtask check-no-panic-family` — panic-family findings vs. `policy/no-panic-allowlist.toml`
5. `cargo xtask check-file-policy` — non-Rust files vs. `policy/non-rust-allowlist.toml`
6. `cargo nextest run --workspace --exclude xtask`, or `cargo test --workspace --exclude xtask` if `cargo-nextest` is not installed. Windows cannot relink the running `xtask.exe`, so `xtask`'s own tests run in ci-full.

The CI Fast workflow also lints the GitHub Actions workflows and runs the merge-queue adapter's Python tests before `ci-fast`.

Target time: under 5 minutes.

The three policy gates are documented in [docs/CLIPPY_POLICY.md](docs/CLIPPY_POLICY.md), [docs/NO_PANIC_POLICY.md](docs/NO_PANIC_POLICY.md), and [docs/FILE_POLICY.md](docs/FILE_POLICY.md). The source-of-truth files are in [policy/](policy/).

#### Known issues on Windows

Two environmental issues affect Windows contributors:

1. **cmd.exe `%errorlevel%` masking.** In `cmd.exe`, `cargo ... & echo %errorlevel%`
   does **not** reliably report the cargo exit code — `%errorlevel%` is expanded
   at parse time for the compound line, so it often reads `0` even when the
   command failed. Capture the exit code explicitly instead.
2. **ripr badge score is platform-dependent.** The `ripr` binary computes a
   different readiness score on Windows vs Linux for identical repo content
   (see ripr-swarm#1319/#1320). `cargo xtask badges --check` **skips on non-Linux**
   with a warning so Windows contributors don't accidentally write a CI-failing
   value. The committed `badges/ripr.json` is only authoritative when regenerated
   on Linux (i.e., via CI).

Reliable verification on Windows — run the gates directly, and check the exit
code through PowerShell:

```powershell
# Each of these reports its true exit code via $LASTEXITCODE
cargo fmt --all -- --check
cargo build --workspace --all-targets
cargo nextest run --workspace   # or: cargo test --workspace
cargo run -q -p xtask -- check-lint-policy
cargo run -q -p xtask -- check-no-panic-family
cargo run -q -p xtask -- check-file-policy
```

If `cmd.exe` must be used, capture the exit code with `call echo` and an
escaped percent: `cmd /c "cargo run -q -p xtask -- ci-fast & call echo %^errorlevel%"`.

### Fallible test helpers

When writing a new test, prefer the fallible-helper macros from
`faultline-fixtures::fallible` over `unwrap()`/`expect()`/`panic!()`:

```rust
use faultline_fixtures::{ensure, ensure_eq, require_some, require_ok};

#[test]
fn parses_valid_input() -> Result<(), anyhow::Error> {
    let parsed = require_ok!("42".parse::<i32>(), "expected to parse 42");
    ensure_eq!(parsed, 42);
    ensure!(parsed > 0, "value must be positive (got {parsed})");
    Ok(())
}
```

On failure each helper returns an error with the supplied message. A test using these does not contribute to the no-panic
allowlist.

### ci-full (pull requests)

Runs the same formatting, clippy, and policy gates as ci-fast, then the full test suite with snapshot detection, then the schema and scenario checks:

```bash
cargo xtask ci-full
# or
just ci-full
```

After the static gates it runs:
- `cargo insta test --workspace`, which runs every test once and fails on a changed snapshot. On Windows `xtask` is excluded there and tested in a separate target directory (`target/xtask-self-test`).
- JSON Schema drift detection for `schemas/analysis-report.schema.json` and the three queue schemas
- The scenario atlas check (`cargo xtask check-scenarios`)

Requires `cargo-insta`.

The CI Full workflow also runs the release-workflow and merge-queue adapter tests, `cargo xtask release-compat`, and the RIPR evidence commands described in [docs/VERIFICATION.md](docs/VERIFICATION.md).

Target time: under 10 minutes.

### ci-extended (manual only)

Supply-chain checks followed by mutation testing. The workflow starts only by manual dispatch, because known surviving mutants make its mutation step fail:

```bash
cargo xtask release-check  # or: just release-check
cargo xtask mutants        # or: just mutants
```

This tier covers:
- Supply-chain checks: `cargo-deny`, `cargo-audit`, `cargo-semver-checks`
- Mutation testing via `cargo-mutants`

Pushes to `main` and `release/**` and the release tags get the supply-chain checks from the Release Check workflow (`.github/workflows/release.yml`).

Requires external tools: `cargo-mutants`, `cargo-deny`, `cargo-audit`, `cargo-semver-checks`. The xtask will tell you what to install if anything is missing.

> **Note on fuzz testing:** faultline-rs supports fuzz targets (via `cargo xtask fuzz`), but the current `ci-extended` workflow (`.github/workflows/ci-extended.yml`) does not execute fuzz automatically. Fuzz is available as a manual tool for local exploration — see [How to Run Fuzz Tests](#how-to-run-fuzz-tests) below.

## How to Add a New Property Test

1. Choose the crate. Domain logic tests go in domain crates; boundary behavior tests go in adapter crates.

2. Add `proptest` to the crate's `[dev-dependencies]` if not already present:
   ```toml
   [dev-dependencies]
   proptest = { workspace = true }
   ```

3. Write the property test with at least 100 cases:
   ```rust
   use proptest::prelude::*;

   proptest! {
       #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

       #[test]
       fn prop_my_invariant(input in arb_my_input()) {
           let result = my_function(input);
           prop_assert!(result.is_valid());
       }
   }
   ```

4. If you need generators, add them to `faultline-fixtures/src/arb.rs` for reuse across crates.

5. Add an entry to [docs/scenarios/scenario_index.md](docs/scenarios/scenario_index.md) with the scenario name, problem description, generator, crate, and invariant.

6. Run `cargo test -p <crate>` to verify, then `cargo xtask ci-fast` for the workspace and `cargo xtask check-scenarios` for the atlas entry.

## How to Add a New Fixture Scenario

1. Use builders from `faultline-fixtures`:
   ```rust
   use faultline_fixtures::RevisionSequenceBuilder;

   let seq = RevisionSequenceBuilder::exact_boundary(5);
   ```

2. Write the test as a `#[test]` function in the crate's `tests/` directory or inline `#[cfg(test)]` module.

3. Add an entry to [docs/scenarios/scenario_index.md](docs/scenarios/scenario_index.md).

4. If the scenario maps to a requirement, update [docs/scenarios/behavior_map.md](docs/scenarios/behavior_map.md).

5. Run `cargo xtask ci-fast` and `cargo xtask check-scenarios` to verify.

<a id="scenario-atlas"></a>

## Scenario Atlas Check

`cargo xtask check-scenarios` (part of ci-full) compares [docs/scenarios/scenario_index.md](docs/scenarios/scenario_index.md) with the tests in the workspace. Add a row for each test it reports as missing and remove the rows it reports as stale.

<a id="golden-tests"></a>

## How to Update Golden Artifacts

Golden tests use `insta` snapshots to guard artifact stability. Three artifacts are covered:
- `analysis.json` — in `faultline-render`
- `index.html` — in `faultline-render`
- CLI `--help` text — in `faultline-rs`

When a golden test fails after a code change:

1. Run the tests to see the diff:
   ```bash
   cargo test -p faultline-render
   # or
   cargo test -p faultline-rs
   ```

2. Review the changes interactively:
   ```bash
   cargo insta review
   ```

3. Accept the new snapshots if the changes are intentional.

4. Commit the updated `.snap` files alongside your code change.

Or use the xtask shortcut:
```bash
cargo xtask golden
# or
just golden
```

## How to Run Mutation Tests

Mutation testing verifies that the test suite detects meaningful code changes. Currently configured for:
- `faultline-localization` — core narrowing logic and outcome classification
- `faultline-app` — orchestration loop, boundary validation, flake retry, capsule generation
- `faultline-git` — CODEOWNERS parsing, blame frequency, diff output handling
- `faultline-probe-exec` — predicate execution, timeout enforcement, exit code classification
- `faultline-store` — atomic writes, lock files, observation persistence
- `faultline-render` — HTML/JSON/Markdown rendering, suspect surface display, HTML escaping
- `faultline-sarif` — SARIF v2.1.0 export, suspect surface locations
- `faultline-junit` — JUnit XML export, suspect surface in system-out
- `faultline-surface` — suspect surface ranking, scoring, owner hint mapping

```bash
cargo xtask mutants
# or target a specific crate:
cargo xtask mutants --crate faultline-localization
# or
just mutants
```

Without `--crate` this passes `mutants.toml` to `cargo mutants` and covers the crates above. With `--crate` it mutates that crate and ignores `mutants.toml`. Surviving mutants indicate gaps in test coverage.

Requires `cargo-mutants`:
```bash
cargo install cargo-mutants
```

## How to Run Fuzz Tests

Fuzz testing exercises deserialization and export paths with arbitrary input. These targets call shipped code:
- `fuzz_analysis_report` — `AnalysisReport` JSON deserialization in `faultline-types`
- `fuzz_store_json` — deserialization of `observations.json` content into the `faultline-types` observation type (the store crate itself is not called)
- `fuzz_sarif_export` — SARIF serialization with arbitrary reports
- `fuzz_junit_export` — JUnit serialization with arbitrary reports

Three more targets are standalone models. They call no faultline code, so a clean run says nothing about the shipped crates:
- `fuzz_git_diff_parse` — line-based `git diff --name-status` splitting
- `fuzz_html_escape` — HTML escaping
- `fuzz_cli_args` — argument splitting

`cargo xtask fuzz` runs only `fuzz_analysis_report`:

```bash
cargo xtask fuzz --duration 60
# or
just fuzz 60
```

Run any other target directly:
```bash
cargo fuzz run fuzz_sarif_export -- -max_total_time=60
```

Default duration is 60 seconds. Requires a nightly toolchain and `cargo-fuzz`:
```bash
cargo install cargo-fuzz
```

<a id="schema-checks"></a>

## Updating the JSON Schema

If you change any type transitively referenced by `AnalysisReport` or by the queue request, report, or verification types, regenerate the schemas:

```bash
cargo xtask generate-schema
```

CI will catch schema drift with the message `"schema drift detected"` if you forget.

## Cross-References

| Document | Purpose |
|----------|---------|
| [AGENTS.md](AGENTS.md) | Repo overview, command surface, escalation rules |
| [RELEASE.md](RELEASE.md) | Release process and supply-chain checks |
| [MAINTAINERS.md](MAINTAINERS.md) | Code ownership and review expectations |
| [docs/verification-matrix.md](docs/verification-matrix.md) | Full per-crate verification matrix |
| [docs/scenarios/scenario_index.md](docs/scenarios/scenario_index.md) | Scenario atlas — every test indexed |
| [docs/patterns/catalog.md](docs/patterns/catalog.md) | Pattern catalog including Proof-Carrying Change |
