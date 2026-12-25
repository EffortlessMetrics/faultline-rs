# faultline-rs

[![CI Fast](https://github.com/EffortlessMetrics/faultline-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/EffortlessMetrics/faultline-rs/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](https://github.com/EffortlessMetrics/faultline-rs/blob/faultline-rs-v0.2.0/LICENSE)

Find the change that broke a test or build. Give faultline-rs a passing commit,
a failing commit and your command. It runs the command in temporary Git
worktrees and shows you the narrowest window the evidence supports.

You can also investigate a failed merge queue, isolate a bad change
or an interaction, and test the remaining entries together.

## Get started

You need Git, Rust 1.93 or newer, a commit where your command passes, and a commit
where it fails.

To install exactly 0.2.0 from crates.io, run

```bash
cargo install faultline-rs --version =0.2.0 --locked
faultline-rs --version
```

Check [release status](https://github.com/EffortlessMetrics/faultline-rs/issues/124)
or [build the current branch](https://github.com/EffortlessMetrics/faultline-rs/blob/main/BUILDING.md) if the version is unavailable.

Your check
executes code from historical revisions with your permissions. Use a trusted
repository and check, and keep unrelated credentials out of the environment.

From the repository you are investigating, replace `GOOD_COMMIT` with your
known passing commit. This example assumes `cargo test` fails at `HEAD`.

```bash
faultline-rs --good GOOD_COMMIT --bad HEAD --cmd "cargo test"
```

Use your own test or build command if the project needs a different check.
The [first-run guide](https://github.com/EffortlessMetrics/faultline-rs/blob/faultline-rs-v0.2.0/docs/book/src/tutorials/first-run.md) walks through choosing
the commits and reading the result.

## What you get

Open `faultline-report/index.html` in your browser. It shows which commits were
checked, what happened, and where to investigate next. Keep
`faultline-report/analysis.json` alongside it when sharing or automating a run.

| Result | What it means for your investigation |
|--------|--------------------------------------|
| FirstBad | Inspect this adjacent pass/fail pair. The report records how much history remains unchecked. |
| SuspectWindow | Inspect the range and the reasons it could not narrow further. |
| Inconclusive | Check the reported reasons and improve the command or boundaries before trying again. |

## Merge-queue diagnosis

Start with the [runnable two-PR example](https://github.com/EffortlessMetrics/faultline-rs/blob/faultline-rs-v0.2.0/docs/sdlc/merge-queue-recovery.md#try-it-in-a-temporary-repository).
A trusted manifest supplies the baseline, ordered PR heads, checks and actual
failed merge-group commit. Git must support `merge-tree --write-tree`.

```bash
faultline-rs queue diagnose --manifest queue.json --output recovery.json
faultline-rs queue verify --manifest queue.json --plan recovery.json --output verification.json
```

Run the second command with the current manifest only if diagnosis proposed a
plan. Check the exit status and JSON outcome. A changed generation makes the plan
stale. A failed tree comparison or insufficient evidence can prevent recovery.
Faultline never changes the queue or merges a PR.

## What to expect

- You still need to explain and fix the regression after inspecting the reported commits.
- Flaky results, timeouts and commits that cannot be tested can leave a range or an inconclusive result.
- Your command needs to run at older commits with the tools and dependencies it requires.
- A repeated history search reuses observations. Use `--force` to re-probe or `--fresh` to delete that cached run and start over.
- Shareable reports scrub common secret patterns and environment values by default. Review the files before sharing because scrubbing can miss secrets.

## Where to go next

- [Run your first investigation](https://github.com/EffortlessMetrics/faultline-rs/blob/faultline-rs-v0.2.0/docs/book/src/tutorials/first-run.md)
- [Choose a reliable check](https://github.com/EffortlessMetrics/faultline-rs/blob/faultline-rs-v0.2.0/docs/book/src/reference/predicate-contract.md)
- [Use retries, cached results and other options](https://github.com/EffortlessMetrics/faultline-rs/blob/faultline-rs-v0.2.0/docs/book/src/reference/cli-flags.md)
- [Build from source](https://github.com/EffortlessMetrics/faultline-rs/blob/faultline-rs-v0.2.0/BUILDING.md)
- [Report a problem](https://github.com/EffortlessMetrics/faultline-rs/issues)
- [Contribute](https://github.com/EffortlessMetrics/faultline-rs/blob/faultline-rs-v0.2.0/CONTRIBUTING.md)
