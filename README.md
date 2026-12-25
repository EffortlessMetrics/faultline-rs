# faultline-rs

[![CI Fast](https://github.com/EffortlessMetrics/faultline-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/EffortlessMetrics/faultline-rs/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](https://github.com/EffortlessMetrics/faultline-rs/blob/main/LICENSE)

A test or build used to pass. Now it fails, and you are checking commits by hand
to work out where to start.

faultline-rs runs the same command through your Git history and returns the
narrowest regression window supported by the results. You get commits to inspect
and a report showing the evidence behind that result.

## Get started

You need Git 2.33 or newer, Rust 1.93 or newer, a commit where your command
passes, and a commit where it fails.

Install version 0.1.0:

```bash
cargo install faultline-rs --version 0.1.0 --locked
```

To use unreleased changes, [build from source](https://github.com/EffortlessMetrics/faultline-rs/blob/main/BUILDING.md).

From the repository you are investigating, replace `GOOD_COMMIT` with your
known passing commit. This example uses `HEAD` as the failing commit and
`cargo test` as the check:

```bash
faultline-rs --good GOOD_COMMIT --bad HEAD --cmd "cargo test"
```

Use your own test or build command if the project needs a different check.
If Faultline rejects the range as an ambiguous ancestry path, it contains merged
branches. Add `--first-parent` and choose a good commit on the main line of the
bad commit's history.
The [first-run guide](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/book/src/tutorials/first-run.md) walks through choosing
the commits and reading the result.

## What you get

Open `faultline-report/index.html` in your browser. It shows which commits were
checked, what happened, and where to investigate next. Keep
`faultline-report/analysis.json` alongside it when sharing or automating a run.

| Result | What it means for your investigation |
|--------|--------------------------------------|
| FirstBad | The evidence supports a last passing commit and a first failing commit. |
| SuspectWindow | Start with the reported range; the report explains why it could not narrow further. |
| Inconclusive | Check the reported reasons and improve the command or boundaries before trying again. |

## Merge-queue diagnosis

For failed merge queues, `faultline-rs queue diagnose` accepts a versioned JSON
manifest with the baseline, ordered PR entries, checks, and the actual failed
merge-group commit, and emits a machine-readable diagnosis/recovery report.
`faultline-rs queue verify` re-checks a proposed recovery plan and fails closed
on stale evidence. Faultline never mutates a queue or merges a PR. Queue commands
need Git 2.38 or newer, or 2.40 for the `rebase` strategy, and every queued commit
must already be in the local repository with its history. See
[merge-queue recovery](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/sdlc/merge-queue-recovery.md) and the
[GitHub adapter/shadow pilot](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/sdlc/merge-queue-pilot.md).

## What to expect

- You still need to explain and fix the regression after inspecting the reported commits.
- Flaky results, timeouts and commits that cannot be tested can leave a range or an inconclusive result.
- Your command needs to run at older commits with the tools and dependencies it requires.
- Repeated investigations reuse earlier results; `--force` invalidates cached observations and re-probes, and `--fresh` deletes the run directory and starts over.
- Shareable reports scrub common secret patterns and environment values by default. Review the files before sharing; scrubbing cannot recognize every secret.
- `.faultline/runs/` in the investigated repository keeps unredacted commands, environment values and probe output so that a run can resume. Git ignores it automatically. Do not share it.
- The project's automated checks run on Linux only. Windows is supported in the code but has no CI, and macOS is untested. On macOS, and on Linux when Faultline runs from a terminal, a timeout stops only the direct child process, not the processes it started.

## Where to go next

- [Run your first investigation](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/book/src/tutorials/first-run.md)
- [Choose a reliable check](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/book/src/reference/predicate-contract.md)
- [Use retries, cached results and other options](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/book/src/reference/cli-flags.md)
- [Build from source](https://github.com/EffortlessMetrics/faultline-rs/blob/main/BUILDING.md)
- [Report a problem](https://github.com/EffortlessMetrics/faultline-rs/issues)
- [Contribute](https://github.com/EffortlessMetrics/faultline-rs/blob/main/CONTRIBUTING.md)
