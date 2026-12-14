# CLI Flags

Reference for all `faultline-rs` command-line flags.

## Required flags

| Flag | Type | Description |
|------|------|-------------|
| `--good <REV>` | string | Known-good revision (commit hash, tag, or branch) |
| `--bad <REV>` | string | Known-bad revision (commit hash, tag, or branch) |

One of `--cmd` or `--program` is also required (see Predicate flags below).

## Predicate flags

Exactly one of these must be provided:

| Flag | Type | Description |
|------|------|-------------|
| `--cmd <SCRIPT>` | string | Shell command to run as the predicate. Executed via the system shell (or the shell specified by `--shell`) |
| `--program <PATH>` | string | Program to execute directly (no shell). Use `--arg` to pass arguments |

Supporting flags:

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--arg <ARG>` | string (repeatable) | — | Arguments passed to `--program`. Allows hyphen values. Not used with `--cmd` |
| `--kind <KIND>` | string | `custom` | Probe kind label: `build`, `test`, `lint`, `perf-threshold`, `custom` |
| `--shell <SHELL>` | string | system default | Shell for `--cmd` predicates: `sh`, `cmd`, `powershell` |
| `--env <KEY=VALUE>` | string (repeatable) | — | Environment variables injected into the predicate process |
| `--timeout-seconds <N>` | integer | `300` | Maximum seconds per predicate invocation before timeout (indeterminate) |

## Repository flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--repo <PATH>` | path | `.` | Path to the Git repository |
| `--first-parent` | bool | `false` | Use `--first-parent` history traversal instead of `--ancestry-path` |

## Search flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--max-probes <N>` | integer | `64` | Maximum number of predicate invocations before stopping |
| `--monotonicity <MODE>` | `off`, `sample`, `sample:<N>`, `exhaustive` | `off` | Non-monotonic verification budget. `sample` uses 8 probes; finding a contradiction reports a non-monotonic window; sampling without one does not prove absence. `exhaustive` observes every unobserved revision (bounded by `--max-probes`). |
| `--verify-monotonicity` | bool | `false` | Alias for `--monotonicity sample`; conflicts with an explicit `--monotonicity` |

## Output flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--output-dir <PATH>` | path | `faultline-report` | Directory for output artifacts (`analysis.json`, `index.html`) |
| `--no-render` | bool | `false` | Skip HTML report generation; only produce `analysis.json` |

## Run mode flags

These flags are mutually exclusive:

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--resume` | bool | `false` | Explicitly resume from cached observations (default behavior) |
| `--force` | bool | `false` | Invalidate cached observations and re-probe the sequence |
| `--fresh` | bool | `false` | Delete the run directory and start a fresh run |

The installed binary honors all three modes: a warm rerun without flags reuses
cached observations, `--force` clears them and re-probes, and `--fresh` deletes
the run directory before starting again.

If none of these are specified, faultline resumes from cached observations by default.

## Queue subcommands

`faultline-rs queue` exposes the merge-queue diagnosis and recovery-plan
contract without requiring Rust code:

| Command | Purpose |
|---------|---------|
| `queue diagnose --manifest <PATH> --output <PATH>` | Diagnose a versioned queue manifest, propose a recovery plan, and verify a reconstructed queue when proposed; writes a `RecoveryReport` JSON. |
| `queue verify --manifest <PATH> --plan <PATH> --output <PATH>` | Re-check evidence freshness and verify a previously proposed plan; accepts a `RecoveryPlan` or a `RecoveryReport` containing one; writes a `RecoveryVerificationArtifact` JSON. |

`--repo <PATH>` before the subcommand overrides the manifest's `repo_root` when
needed. Exit codes: `0` verified recovery/plan, `1` refused/failed/stale/not
recovered, `3` no action or inconclusive, `2` execution error, `4` invalid
manifest/plan/arguments. Faultline never mutates a queue or merges a PR.

## Examples

Basic usage with a shell command:

```bash
faultline-rs --good v1.0 --bad main --cmd "cargo test"
```

Direct program execution with arguments:

```bash
faultline-rs --good abc123 --bad def456 --program ./test.sh --arg --verbose --arg --fast
```

Custom probe budget and output directory:

```bash
faultline-rs --good v1.0 --bad main --cmd "make test" \
  --max-probes 20 --output-dir ./results
```

With environment variables and explicit shell:

```bash
faultline-rs --good v1.0 --bad main \
  --cmd "npm test" --shell sh \
  --env CI=true --env NODE_ENV=test
```
