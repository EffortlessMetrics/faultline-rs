# How to Use the Reproduce Subcommand

This guide explains how to use `faultline-rs reproduce` to get the recorded details of a probe from a completed run, and a script that repeats it. The command itself does not check out a commit or run the predicate.

## When to use reproduce

Use the reproduce subcommand when:
- You want to manually verify a result at a specific commit
- You need to debug why a predicate passed or failed at a boundary commit
- You want to share reproduction steps with a colleague

## Step 1: Run faultline and note the output directory

```bash
faultline-rs --repo . --good v1.0 --bad main \
  --cmd "cargo test" --output-dir regression-report
```

## Step 2: Show the boundary probes

By default, `reproduce` selects the boundary commits (the last-good and first-bad):

```bash
faultline-rs reproduce --run-dir regression-report
```

This prints each commit with its timeout, working directory, predicate, and environment variables. If the outcome is `Inconclusive`, it prints every probed commit.

## Step 3: Select a specific commit

To show the probe for a specific commit, give its full SHA or an unambiguous prefix of at least 4 characters:

```bash
faultline-rs reproduce --run-dir regression-report --commit abc1234
```

## Step 4: Generate a shell script

Use `--shell` to print a POSIX shell script instead of the summary:

```bash
faultline-rs reproduce --run-dir regression-report --commit abc1234 --shell
```

The script includes:
- `cd` to the root of the repository that was analysed
- `git checkout` of the target commit
- Environment variables, with recorded values left out by default
- The predicate command with timeout

The script changes the checkout it runs in: it leaves that repository at the target commit with a detached `HEAD`. Commit or stash your work first, and return to your branch afterwards with `git switch <branch>`. To keep your own checkout as it is, change the `cd` line to another clone.

You can save this script, share it, or modify it for debugging:

```bash
faultline-rs reproduce --run-dir regression-report --commit abc1234 --shell > repro.sh
chmod +x repro.sh
./repro.sh
```

With `--shell` and no `--commit`, the output is one script that runs each selected commit in turn, prints `<sha>: exit N` for each, and exits nonzero if any of them did.

## Step 5: Supply redacted values

Environment values are redacted by default. The script then exits `125` with a message until you set those variables yourself:

```bash
API_URL=http://localhost:8080 ./repro.sh
```

It uses any value already set in the calling environment and says so on standard error.

If a secret in the predicate was scrubbed, the script also refuses to run until you restore the value and remove the check. To generate a script with the raw values, read the stored run instead of the shareable report. The flags go before the subcommand:

```bash
faultline-rs --unsafe-include-env --unsafe-include-output \
  reproduce --run-dir .faultline/runs/<run-id> --shell
```

The run id is printed at the end of each run. These flags cannot recover values from an `analysis.json` that is already redacted, and the resulting script should not be shared.

## How it works

Each faultline run generates a `ReproductionCapsule` for every probed commit. The capsule captures:
- The exact commit SHA
- The predicate command (program or shell command)
- Environment variables set with `--env`
- The root of the analysed repository, as the working directory
- Timeout in seconds

The `reproduce` subcommand reads the report from the run directory, finds the capsule for the requested commit, and prints it as a summary or as a script.

## Notes

- Shell-special characters in predicate arguments and environment values are escaped in the generated script.
- The run directory must contain a valid `analysis.json` or `report.json`.
- The script runs in the repository itself, not in a clean probe checkout. Untracked files, build output, and submodules you have there can change the result.
- The script needs a POSIX shell and the `timeout` command. Without `timeout`, for example on a default macOS installation, remove `timeout N` from the predicate command at the end.
- `cmd` and PowerShell predicates need a host that has those shells, such as Git Bash on Windows; elsewhere the script exits `125`. Run a `cmd` predicate that contains double quotes or line breaks directly in `cmd`, and a PowerShell predicate that begins with `using` or `param` directly in PowerShell.
- The predicate gets empty standard input from `/dev/null`. If it read input when it was probed, which is possible on Linux and macOS, change that redirect at the end of the script.
- After a PowerShell predicate, the script adds the same exit handling that Faultline uses, so a failed native command keeps its exit code, such as `125`.
- In Git Bash, the script sets `MSYS2_ARG_CONV_EXCL` and `MSYS2_ENV_CONV_EXCL` so that recorded values are not rewritten as Windows paths. A program run with `--program` inherits these settings.
