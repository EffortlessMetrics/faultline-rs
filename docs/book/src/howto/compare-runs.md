# How to Compare Successive Faultline Runs

This guide explains how to use the `diff-runs` subcommand to compare two faultline runs and answer "did we narrow the problem?"

## When to use diff-runs

Use run comparison when:
- You re-ran faultline after fixing a flaky test and want to see if the outcome improved
- You increased the probe budget and want to see if the window narrowed
- You want to track regression investigation progress across multiple runs

## Step 1: Run faultline twice

Run faultline with different parameters or at different times, saving each to a separate output directory:

```bash
# First run
faultline-rs --repo . --good v1.0 --bad main \
  --cmd "cargo test" --output-dir run-1

# Second run (e.g., with a higher limit than the default of 64)
faultline-rs --repo . --good v1.0 --bad main \
  --cmd "cargo test" --max-probes 128 --output-dir run-2
```

## Step 2: Compare the runs

```bash
faultline-rs diff-runs --left run-1 --right run-2
```

This produces a human-readable summary showing what changed between the two runs.

## Step 3: Read the comparison output

The comparison reports these fields. The names are those in the JSON output; the
text output uses shorter labels such as `outcome` and `window`.

| Field | Meaning |
|-------|---------|
| `outcome_changed` | Whether the outcome type (e.g., SuspectWindow → FirstBad) or its boundary commits changed |
| `confidence_delta` | Change in confidence score (positive = improved). An `Inconclusive` outcome counts as 0 |
| `window_width_delta` | Change in suspect window width (negative = narrower, better). An `Inconclusive` outcome counts as the whole searched range |
| `probes_reused` | How many commits have the same result class in both runs. It does not mean the second run used the first run's cache |
| `suspect_paths_added` | New paths in the suspect surface |
| `suspect_paths_removed` | Paths no longer in the suspect surface |
| `ambiguity_reasons_added` | Ambiguity reasons only in the second run |
| `ambiguity_reasons_removed` | Ambiguity reasons only in the first run |

A change in confidence or ambiguity reasons alone does not set `outcome_changed`.
A change in only the verification basis of a `FirstBad` result is not reported.

## Step 4: Get JSON output

For machine consumption, add `--json`:

```bash
faultline-rs diff-runs --left run-1 --right run-2 --json
```

This outputs the full `RunComparison` struct as JSON, suitable for scripting or CI integration.

## Tips

- A self-comparison (same report twice) always yields zero diff: no outcome change, zero deltas, all probes reused.
- Reports with different schema versions can be compared. The command fails with exit code `2` only if a report cannot be found or read.
- The exit code is `0` whether or not the runs differ. Use `--json` to act on the result in a script.
- Use run comparison in CI to detect when a code change affects regression investigation results.
