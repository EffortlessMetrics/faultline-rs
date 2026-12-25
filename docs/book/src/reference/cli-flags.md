# CLI Flags

Reference for all `faultline-rs` command-line flags and subcommands.

## Required flags

| Flag | Type | Description |
|------|------|-------------|
| `--good <REV>` | string | Known-good revision (commit hash, tag, or branch) |
| `--bad <REV>` | string | Known-bad revision (commit hash, tag, or branch) |

These are required to localize a regression. The [report subcommands](#report-subcommands)
and [queue subcommands](#queue-subcommands) do not use them.

One of `--cmd` or `--program` is also required (see Predicate flags below).

## Predicate flags

Exactly one of these must be provided:

| Flag | Type | Description |
|------|------|-------------|
| `--cmd <SCRIPT>` | string | Shell command to run as the predicate. Runs with `cmd` on Windows and `sh` elsewhere, unless `--shell` names another shell |
| `--program <PATH>` | string | Program to execute directly (no shell). Use `--arg` to pass arguments. Give an untracked script its absolute path, because it does not exist in the probe checkout |

Supporting flags:

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--arg <ARG>` | string (repeatable) | — | Arguments passed to `--program`. Allows hyphen values. Not used with `--cmd` |
| `--kind <KIND>` | string | `custom` | Probe kind label: `build`, `test`, `lint`, `perf-threshold`, `custom` |
| `--shell <SHELL>` | string | system default | Shell for `--cmd` predicates: `sh`, `cmd`, `powershell`. On Windows, `cmd` (also the default there) cannot run for a repository on a network path |
| `--env <KEY=VALUE>` | string (repeatable) | — | Environment variables set for the predicate process |
| `--timeout-seconds <N>` | integer | `300` | Maximum seconds per predicate invocation before timeout (indeterminate); 1 to 86400 |

## Repository flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--repo <PATH>` | path | `.` | Path to the Git repository, or a directory inside it. Runs are stored in `.faultline/runs/` under this path |
| `--first-parent` | bool | `false` | Follow only the first parent of each merge. The good commit must be on the first-parent chain of the bad commit |

By default, the commits between good and bad must form a single line. If branches
were merged in that range, the run stops with exit code `4` and suggests
`--first-parent`.

Each probe runs in a temporary checkout under `.faultline/scratch/` in the
repository. See [where each probe runs](../explanations/localization.md#where-each-probe-runs)
for what that checkout contains and how to isolate it from your own checkout.

## Search flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--max-probes <N>` | integer | `64` | Limit on commits probed, not on predicate executions; see below. At least 1 |
| `--monotonicity <MODE>` | `off`, `sample`, `sample:<N>`, `exhaustive` | `off` | Non-monotonic verification budget. `sample` uses at most 8 sampling probes and `sample:<N>` at most N; finding a contradiction reports a non-monotonic window; sampling without one does not prove absence. After a sampled contradiction, narrowing resumes within `--max-probes`, so more than N extra probes may run; if `--max-probes` runs out first, the outcome is `Inconclusive`. `exhaustive` observes every unobserved revision (bounded by `--max-probes`). |
| `--verify-monotonicity` | bool | `false` | Alias for `--monotonicity sample`; conflicts with an explicit `--monotonicity` |
| `--retries <N>` | integer | `0` | Additional predicate executions per commit for flake detection; at most 10 |
| `--stability-threshold <N>` | number | `1.0` | Smallest share of matching results, from 0.0 to 1.0, for a commit to count as stable. Only used with `--retries` |

What `--max-probes` bounds:

- Narrowing stops when that many commits have a result, counting the two boundary
  commits and any cached results.
- Both boundary commits are always probed, so `--max-probes 1` still probes two.
- Probes added by `--monotonicity` are counted without the boundaries, so such a
  run can probe up to two commits more than the limit.
- Each probed commit runs the predicate `1 + --retries` times. For example,
  `--max-probes 10 --retries 5` can run the predicate 60 times.

See [Using Flake Retries](../howto/use-flake-retries.md) for choosing retry values.

## Output flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--output-dir <PATH>` | path | `faultline-report` | Directory for output artifacts (`analysis.json`, `index.html`, and `dossier.md` with `--markdown`) |
| `--no-render` | bool | `false` | Skip HTML report generation. `analysis.json` is still written, and `dossier.md` with `--markdown` |
| `--markdown` | bool | `false` | Also write a Markdown dossier, `dossier.md` |
| `--unsafe-include-env` | bool | `false` | Write raw environment variable values instead of `[REDACTED]`. May leak secrets |
| `--unsafe-include-output` | bool | `false` | Do not scrub known secret patterns from output, commands, and paths. May leak secrets |

The two `--unsafe-*` flags also apply to `reproduce`, `export-markdown`, `bundle`,
and `queue diagnose`. Put them before the subcommand. They cannot restore values
that were already redacted in an `analysis.json`.

## Run mode flags

These flags are mutually exclusive:

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--resume` | bool | `false` | Explicitly resume from cached observations (default behavior) |
| `--force` | bool | `false` | Invalidate cached observations and re-probe the sequence |
| `--fresh` | bool | `false` | Delete the run directory and start a fresh run |

If none of these are specified, faultline resumes from cached observations by default.

A run is identified by its repository path, revisions as typed, history mode,
predicate, environment, timeout, and search flags. Changing any of them starts a
separate run with no cached observations. If a cached result is wrong because the
environment was broken, use `--force`.

## Report subcommands

These read a completed run. `<PATH>` is a run directory or a report file: an
output directory with `analysis.json`, or a directory under `.faultline/runs/`
with the unredacted `report.json`, which is preferred when both files exist.

| Command | Purpose |
|---------|---------|
| `reproduce --run-dir <PATH>` | Print the recorded commit, predicate, timeout, and environment names for the boundary commits. Does not run anything |
| `diff-runs --left <PATH> --right <PATH>` | Compare two runs |
| `export-markdown --run-dir <PATH>` | Print the Markdown dossier to standard output |
| `inspect-run --run-dir <DIR>` | List the files in a run directory and summarize its `report.json`. Accepts only a directory |
| `bundle --source <PATH> --output <PATH>` | Write `analysis.json`, `index.html`, and `dossier.md` to a directory or archive for sharing |

Their options:

| Command | Flag | Default | Description |
|---------|------|---------|-------------|
| `reproduce` | `--commit <SHA>` | boundary commits | Select one commit by full SHA or an unambiguous prefix of at least 4 characters |
| `reproduce` | `--shell` | `false` | Print a POSIX shell script instead of the summary |
| `diff-runs` | `--json` | `false` | Print the comparison as JSON |
| `inspect-run` | `--json` | `false` | Print the result as JSON |
| `bundle` | `--include-sarif` | `false` | Add `results.sarif.json` |
| `bundle` | `--include-junit` | `false` | Add `results.junit.xml` |
| `bundle` | `--format <FORMAT>` | `dir` | `dir` or `tar-gz` |

See [Reproducing a Probe](../howto/reproduce-probe.md) and
[Comparing Runs](../howto/compare-runs.md).

## Queue subcommands

`faultline-rs queue` exposes the merge-queue diagnosis and recovery-plan
contract without requiring Rust code:

| Command | Purpose |
|---------|---------|
| `queue diagnose --manifest <PATH> --output <PATH>` | Diagnose a versioned queue manifest, propose a recovery plan, and verify a reconstructed queue when proposed; writes a `RecoveryReport` JSON. |
| `queue verify --manifest <PATH> --plan <PATH> --output <PATH>` | Re-check evidence freshness and verify a previously proposed plan; accepts a `RecoveryPlan` or a `RecoveryReport` containing one; writes a `RecoveryVerificationArtifact` JSON. |

`--repo <PATH>` before the subcommand overrides the manifest's `repo_root`.
Faultline never mutates a queue or merges a PR.

- The manifest's `base`, entry heads, and `expected_failed_commit` must be full
  commit ids, and `policy.search.flake_policy.retries` must be `0`.
- These commands need Git 2.38 or later, or 2.40 for the `rebase` strategy. Fetch
  every queued commit with its history first.
- Reports redact check environment values and scrub known secret patterns by
  default. The manifest itself is not redacted.

See [Exit Codes](exit-codes.md#subcommand-exit-codes) for the queue exit codes, and
[merge-queue diagnosis and recovery](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/sdlc/merge-queue-recovery.md)
for the manifest contract, evidence rules, and limits.

## Examples

Basic usage with a shell command:

```bash
faultline-rs --good v1.0 --bad main --cmd "cargo test"
```

Direct program execution with arguments:

```bash
faultline-rs --good abc123 --bad def456 --program "$HOME/check.sh" --arg --verbose --arg --fast
```

Custom commit limit and output directory:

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
