# Find where a regression began

Your test or build passed at an earlier commit and fails now. Use faultline-rs to
find the smallest window the results support, then inspect those commits.

## Start with a check you trust

Choose a command you can run repeatedly at older commits. Confirm that it passes
at your good commit and fails at your bad commit. If `cargo test` captures the
problem, use that same command throughout the investigation.

Run only trusted commands and history. A temporary worktree protects your
checkout but still allows the command to use your files, network and credentials.

You need Git and Rust 1.93 or newer. For the exact 0.1.0 release, run

```bash
cargo install faultline-rs --version =0.1.0 --locked
faultline-rs --version
```

If that version is unavailable, check [release status](https://github.com/EffortlessMetrics/faultline-rs/issues/122) or [build from source](https://github.com/EffortlessMetrics/faultline-rs/blob/main/BUILDING.md).
Check that the executable reports `faultline-rs 0.1.0`.

## Run the investigation

From your project's directory, replace `GOOD_COMMIT` with a commit where the
check passes. Use `HEAD` as the bad commit only if the check fails there.

```bash
faultline-rs --good GOOD_COMMIT --bad HEAD --cmd "cargo test"
```

For a different check, replace `cargo test` with your command. Choose the shell
with `--shell` when needed. To run a program directly, use `--program` and supply
each argument with `--arg`.
The [command contract](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/book/src/reference/predicate-contract.md) explains passing,
failing, skipped and timed-out checks.

## Read the evidence

Open `faultline-report/index.html` in your browser. It shows the checked commits,
their results and the reported regression window.
Keep `faultline-report/analysis.json` when you need to share or automate the run.

| Result | What to do next |
|--------|-----------------|
| FirstBad | Compare the adjacent passing and failing commits. Check `basis` for unexamined history. |
| SuspectWindow | Inspect the reported range and the reasons that kept it from narrowing further. |
| Inconclusive | Read the reasons, correct the command or boundaries, and run again. |

The result points you toward changes to investigate. You still need to establish
the cause and fix it. A flaky command, a timeout or an untestable commit may leave
a range rather than one commit.

## Improve or share the run

- Use `--retries` for a command that sometimes changes its result.
- Repeat the command to reuse cached observations. Add `--force` to invalidate
  them and retest, or `--fresh` to delete this run and start over.
  See [run modes](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/book/src/reference/cli-flags.md#run-mode-flags).
- If a later change may have repaired an earlier failure, use
  `--monotonicity exhaustive` and check whether the budget covered the sequence.
- For a failed merge group, try the [two-entry queue example](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/sdlc/merge-queue-recovery.md#try-it-in-a-temporary-repository).
- Use `--output-dir` to keep separate investigations in different folders.
- Review reports before sharing them, even though common secret patterns and
  environment values are scrubbed by default.

See [CLI options](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/book/src/reference/cli-flags.md) for the full command reference.
For automated consumers, use the [report reference](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/book/src/reference/artifact-schema.md).
