# Find where a regression began

Your test or build passed at an earlier commit and fails now. Use faultline-rs to
find the smallest window the results support, then inspect those commits.

## Start with a check you trust

Choose a command you can run repeatedly at older commits. Confirm that it passes
at your good commit and fails at your bad commit. If `cargo test` captures the
problem, use that same command throughout the investigation.

You need Git 2.33 or newer and Rust 1.93 or newer. Install version
0.1.0:

```bash
cargo install faultline-rs --version 0.1.0 --locked
```

You can also [build from source](https://github.com/EffortlessMetrics/faultline-rs/blob/main/BUILDING.md).
The executable is named `faultline-rs`.

## Run the investigation

From your project's directory, replace `GOOD_COMMIT` with a commit where the
check passes. Use `HEAD` as the bad commit only if the check fails there:

```bash
faultline-rs --good GOOD_COMMIT --bad HEAD --cmd "cargo test"
```

If the history between the two commits contains merged branches, the run may stop
and ask you to add `--first-parent`. The good commit must then be on the main line
of the bad commit.

For a different check, replace `cargo test` with your command. Choose the shell
with `--shell` when needed. To run a program directly, use `--program` and supply
each argument with `--arg`.
The [command contract](../reference/predicate-contract.md) explains passing,
failing, skipped and timed-out checks.

Each check runs in a fresh checkout of the commit being tested. Untracked and
ignored files are not there, so give a helper script its absolute path. Tools
that look for configuration in parent directories can still find files from your
own checkout. If your project has submodules, or a check passes by hand but fails
at the good commit, read
[where each probe runs](../explanations/localization.md#where-each-probe-runs).

## Read the evidence

Open `faultline-report/index.html` in your browser. It shows the checked commits,
their results and the reported regression window.
Keep `faultline-report/analysis.json` when you need to share or automate the run.

| Result | What to do next |
|--------|-----------------|
| FirstBad | Compare the last passing and first failing commits and investigate the relevant changes. |
| SuspectWindow | Inspect the reported range and the reasons that kept it from narrowing further. |
| Inconclusive | Read the reasons, correct the command or boundaries, and run again. |

The result points you toward changes to investigate. You still need to establish
the cause and fix it. A flaky command, a timeout or an untestable commit may leave
a range rather than one commit.

## Improve or share the run

- Use `--retries` for a command that sometimes changes its result; see
  [flake retries](../howto/use-flake-retries.md).
- Repeating the same command reuses its previous results. After you fix the
  environment the check needs, add `--force` to run every check again, or
  `--fresh` to delete the saved run and start over; see
  [run mode flags](../reference/cli-flags.md#run-mode-flags).
- Use `--output-dir` to keep separate investigations in different folders.
- Review reports before sharing them, even though common secret patterns and
  environment values are scrubbed by default.
- Do not share `.faultline/runs/` in the repository you investigated. It keeps
  unredacted commands, environment values and output so that a run can resume.
  Git ignores it automatically.

See [CLI options](../reference/cli-flags.md) for the full command reference.
For automated consumers, use the [report reference](../reference/artifact-schema.md).
