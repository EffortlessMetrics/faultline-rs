# Inspect a recorded probe

A completed history search can include reproduction capsules in its report.
The `reproduce` command prints details or a script for a recorded commit.
It does not check out a revision or run the command.

## Inspect the boundary

Use the output directory from your investigation. For example, if `cargo test`
passes at `v1.0` and fails at `main`, run

```bash
faultline-rs --good v1.0 --bad main --cmd "cargo test" --output-dir regression-report
faultline-rs reproduce --run-dir regression-report
```

The summary includes the commit, timeout, working directory and predicate.
Without `--commit` the CLI selects the recorded boundaries when available.
For an inconclusive result with no boundary it prints all available capsules.

## Select a single recorded commit

Copy the full commit ID from the report or summary into `COMMIT`. An
abbreviated hash or branch name will not match the stored ID.

```bash
faultline-rs reproduce --run-dir regression-report --commit "$COMMIT"
faultline-rs reproduce --run-dir regression-report --commit "$COMMIT" --shell > repro.sh
```

Inspect the generated script before using it. It can change the checked-out
revision and execute project code. Check its paths, shell assumptions and
environment on a disposable checkout. A temporary worktree may already have
been removed. Restore needed redacted values privately. Inspect the summary
and script for sensitive text before sharing either one.

The loader accepts `report.json` and `analysis.json`, preferring the local
full-fidelity report if both are present. An absent capsule produces an error.
See [artifact contracts](../reference/artifact-schema.md) and
[run modes](../reference/cli-flags.md#run-mode-flags) for rerunning checks.
