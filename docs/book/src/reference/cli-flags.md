# CLI Flags

Reference for all `faultline-rs` command-line flags.

## Required flags for history searches

| Flag | Type | Description |
|------|------|-------------|
| `--good <REV>` | string | Known-good revision (commit hash, tag, or branch) |
| `--bad <REV>` | string | Known-bad revision (commit hash, tag, or branch) |

One of `--cmd` or `--program` is also required (see Predicate flags below).

## Predicate flags

Choose exactly one predicate form.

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
| `--timeout-seconds <N>` | integer | `300` | Deadline per invocation (1–86,400 seconds). Cleanup can add time after a timeout. |

## Repository flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--repo <PATH>` | path | `.` | Path to the Git repository |
| `--first-parent` | bool | `false` | Use `--first-parent` history traversal instead of `--ancestry-path` |

## Search flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--max-probes <N>` | integer | `64` | Positive search budget. Endpoint checks and retries can add launches beyond this number. |
| `--monotonicity <MODE>` | `off`, `sample`, `sample:<N>`, `exhaustive` | `off` | Check for a later repair. `sample` requests up to 8 extra observations. `exhaustive` checks unobserved revisions until a contradiction or the budget stops it. Inspect `basis` to see coverage. |
| `--verify-monotonicity` | bool | `false` | Alias for `--monotonicity sample`. Conflicts with an explicit `--monotonicity` |
| `--retries <N>` | integer | `0` | Additional attempts per probe, up to 10 |
| `--stability-threshold <P>` | number | `1` | Fraction from 0 through 1 that the most frequent result must reach for a stable flake signal |

Use `--max-probes` for a history search budget. The program checks both
endpoints before its narrowing loop. Cached observations, retries and
monotonicity checks affect how many times the command actually runs.
For queues use the manifest policy, including `max_total_probes` for a
limit on new launches across the investigation.

## Output flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--output-dir <PATH>` | path | `faultline-report` | Directory for output artifacts (`analysis.json`, `index.html`) |
| `--no-render` | bool | `false` | Write `analysis.json` without rendering HTML or Markdown |
| `--markdown` | bool | `false` | Also render `dossier.md` |
| `--unsafe-include-env` | bool | `false` | Allow raw environment values in shareable output |
| `--unsafe-include-output` | bool | `false` | Disable common secret scrubbing in output |

Inspect artifacts before sharing. The unsafe flags can disclose credentials.
Local `.faultline/runs/` records keep full data. Protect those files even
with default output settings.

## Run mode flags

Choose at most one history search mode.

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--resume` | bool | `false` | Explicitly resume from cached observations (default behavior) |
| `--force` | bool | `false` | Invalidate cached observations and re-probe the sequence |
| `--fresh` | bool | `false` | Delete the run directory and start a fresh run |

A warm search reuses observations by default. `--output-dir` controls where
reports go. Changing it alone does not force a new probe.

## Completed runs

| Command | Purpose |
|---------|---------|
| `inspect-run --run-dir <DIR> [--json]` | Explain the files in a run |
| `reproduce --run-dir <DIR> [--commit <SHA>] [--shell]` | Show a reproduction capsule or print its script |
| `diff-runs --left <FILE> --right <FILE> [--json]` | Compare two analysis reports |
| `export-markdown --run-dir <DIR>` | Print a Markdown dossier |
| `bundle --source <PATH> --output <PATH> [--format <FORMAT>]` | Use `dir` or `tar-gz`. Add `--include-sarif` or `--include-junit` as needed |

## Queue subcommands

`faultline-rs queue` exposes the merge-queue diagnosis and recovery-plan
contract without requiring Rust code:

| Command | Purpose |
|---------|---------|
| `queue diagnose --manifest <PATH> --output <PATH>` | Diagnose a versioned queue manifest, propose a recovery plan, and verify a reconstructed queue when proposed; writes a `RecoveryReport` JSON. |
| `queue verify --manifest <PATH> --plan <PATH> --output <PATH>` | Re-check evidence freshness and verify a previously proposed plan; accepts a `RecoveryPlan` or a `RecoveryReport` containing one; writes a `RecoveryVerificationArtifact` JSON. |

Use an absolute `--repo <PATH>` before `queue` to override `repo_root`.
The default `.` leaves the manifest path in effect. Redaction
opt-outs also go before `queue`. Configure checks, retries, timeouts and
budgets in the manifest. Both commands can execute its code. Choose trusted
inputs and an isolated environment.

See the [runnable queue example](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/sdlc/merge-queue-recovery.md#try-it-in-a-temporary-repository)
and [exit codes](exit-codes.md). Verification never merges a PR or changes
a queue.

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
