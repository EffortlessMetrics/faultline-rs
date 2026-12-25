# How to Use --retries and --stability-threshold

This guide explains how to configure faultline's flake-aware probing when your predicate produces inconsistent results.

## When to use flake retries

Enable retries when:
- Your predicate is known to be flaky (intermittent pass/fail on the same code)
- A previous run produced `SuspectWindow` with `NonMonotonicEvidence`
- The reported result does not match what you see when you run the predicate by hand

## Step 1: Add --retries

The `--retries` flag sets how many additional probe attempts faultline makes per commit (on top of the initial probe), up to 10:

```bash
faultline-rs \
  --repo . --good v1.0 --bad main \
  --cmd "cargo test" \
  --retries 3
```

This runs the predicate 4 times at each probed commit (1 initial + 3 retries). The final classification is the most frequent result. A tie is resolved in the order fail, pass, skip, indeterminate.

## Step 2: Set --stability-threshold

The `--stability-threshold` flag (0.0–1.0) controls how much agreement is required to consider a result stable:

```bash
faultline-rs \
  --repo . --good v1.0 --bad main \
  --cmd "cargo test" \
  --retries 3 \
  --stability-threshold 0.75
```

A commit is classified as stable if the proportion of the most-frequent result meets or exceeds the threshold. With threshold 0.75 and 4 runs, at least 3 must agree.

## Step 3: Interpret FlakeSignal in the report

Each observation in the report includes a `flake_signal` when retries are enabled:

```json
{
  "total_runs": 4,
  "pass_count": 3,
  "fail_count": 1,
  "skip_count": 0,
  "indeterminate_count": 0,
  "is_stable": true
}
```

- `is_stable: true` — the result met the threshold; the majority-vote class is used
- `is_stable: false` — the result did not meet the threshold; the majority-vote class is still used, but confidence is lowered

## Choosing a threshold

| Threshold | Behavior | Best for |
|-----------|----------|----------|
| `1.0` (default) | All runs must agree | Reliable predicates |
| `0.75` | 75% agreement | Occasional flakes |
| `0.5` | At least half agree | Highly flaky predicates |

## Notes

- With `--retries 0` (the default), no `FlakeSignal` is attached to observations and no retry logic runs.
- Higher retry counts increase accuracy but also increase total probe time proportionally. `--max-probes` limits commits, not executions, so it does not offset them.
- One unstable observation anywhere in the run lowers `FirstBad` confidence from 95 to 65 and `SuspectWindow` confidence from 65 to 25. A window that is already at 25 stays there.
- Changing `--retries` or `--stability-threshold` starts a new run; results from earlier settings are not reused.
- Retries do not apply to `queue diagnose`, which runs each check once per queue state and rejects a manifest that asks for retries.
