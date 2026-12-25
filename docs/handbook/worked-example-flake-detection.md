# Worked Example: Handling a Flaky Test with Flake-Aware Probing

This walkthrough demonstrates how to use faultline's flake-aware probing to get reliable results when your predicate is flaky — that is, it sometimes passes and sometimes fails on the same commit.

## Scenario

You're bisecting a test failure, but the failing test is known to be intermittent. A plain faultline run stops at the first adjacent pass/fail pair, so a single flaky result can produce a wrong boundary. You add `--monotonicity sample` to look for contradictions, and faultline reports a `SuspectWindow` with low confidence because the results are inconsistent.

## Step 1: Run faultline without flake detection (the problem)

```bash
faultline-rs \
  --repo . \
  --good v1.0 \
  --bad main \
  --cmd "cargo test --lib test_network_timeout" \
  --monotonicity sample
```

The command prints (commit IDs shortened here):

```
outcome      SuspectWindow  lower=def5678 upper=abc1234 confidence=25(low) reasons=[non-monotonic evidence]
```

The low confidence and non-monotonic evidence suggest the predicate may be flaky: a commit that should pass is occasionally failing, or vice versa. They can also mean that the regression was repaired and reintroduced, so check before assuming flakiness.

## Step 2: Enable flake-aware probing

Re-run with `--retries` and `--stability-threshold`:

```bash
faultline-rs \
  --repo . \
  --good v1.0 \
  --bad main \
  --cmd "cargo test --lib test_network_timeout" \
  --monotonicity sample \
  --retries 3 \
  --stability-threshold 0.75
```

This tells faultline:
- **`--retries 3`**: Probe each selected commit 4 times (1 initial + 3 retries).
- **`--stability-threshold 0.75`**: A commit is considered stable if at least 75% of its probe results agree.

## Step 3: Understand the FlakeSignal

With retries enabled, each observation in the report now includes a `FlakeSignal`:

```json
{
  "commit": "abc1234",
  "class": "Fail",
  "flake_signal": {
    "total_runs": 4,
    "pass_count": 1,
    "fail_count": 3,
    "skip_count": 0,
    "indeterminate_count": 0,
    "is_stable": true
  }
}
```

In this example, the commit was probed 4 times: 3 failures and 1 pass. Since 75% (3/4) of results agree on `Fail`, and the stability threshold is 0.75, the signal is classified as **stable**. The majority-vote result (`Fail`) is used for localization.

## Step 4: Read the improved outcome

The flake-aware run produces a cleaner result:

```
outcome      FirstBad  last_good=def5678 first_bad=abc1234 confidence=95(high)
```

By retrying and using majority vote, faultline reduced the effect of the flaky predicate and reported one regression commit with high confidence.

## Step 5: Check for unstable observations

If some commits remain unstable even after retries, the report flags them. Look for observations where `flake_signal.is_stable == false`:

```json
{
  "commit": "xyz9999",
  "class": "Fail",
  "flake_signal": {
    "total_runs": 4,
    "pass_count": 2,
    "fail_count": 2,
    "skip_count": 0,
    "indeterminate_count": 0,
    "is_stable": false
  }
}
```

Here, results are split 50/50 — below the 0.75 threshold. This observation lowers the outcome confidence: a `FirstBad` drops from 95 (high) to 65 (medium), and a `SuspectWindow` drops to 25 (low). Instability is shown per observation in `flake_signal.is_stable`; it is not listed as an ambiguity reason.

## Step 6: Tune the threshold

The right threshold depends on your predicate's flakiness:

| Threshold | Meaning | Use when |
|-----------|---------|----------|
| `1.0` (default) | All attempts must agree | Predicate is reliable |
| `0.75` | 75% agreement required | Occasional flakes |
| `0.5` | At least half must agree; a tie counts as stable and `Fail` wins it | Highly flaky predicate |

Lower thresholds tolerate more noise but may misclassify borderline commits. Start with `0.75` and adjust based on results.

## Step 7: Reproduce a specific probe

If you want to manually verify a flaky commit, use the reproduction capsule:

```bash
faultline-rs reproduce --run-dir faultline-report --commit abc1234 --shell
```

This prints a shell script; it does not run anything itself. The script changes to the recorded repository, runs `git checkout` there, sets the recorded `--env` values, and runs the predicate with the recorded shell. Environment values are redacted by default, and such a script stops with exit code 125 until you set those variables yourself. The rest of the original environment, such as inherited variables and untracked files, is not recorded, so results can still differ.

## Key takeaways

- Default behavior (retries=0) probes each commit once. Enable `--retries` when you suspect flakiness.
- The `FlakeSignal` records exactly how many times each result was observed, giving you full transparency.
- Unstable observations (below the stability threshold) degrade confidence — faultline never hides uncertainty.
- The stability threshold is a dial: higher values demand more consistency, lower values tolerate more noise.
- Combine flake-aware probing with reproduction capsules to manually verify suspicious commits.
