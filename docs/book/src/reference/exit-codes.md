# Exit Codes

Faultline uses distinct exit codes to communicate the analysis outcome to calling processes and CI systems.

## History search exit codes

| Exit code | Operator code | Meaning |
|-----------|--------------|---------|
| `0` | `Success` | `FirstBad` — directly observed adjacent pass/fail pair |
| `1` | `SuspectWindow` | `SuspectWindow` — regression narrowed to a range with ambiguity |
| `2` | `ExecutionError` | Runtime error (I/O failure, Git error, etc.) |
| `3` | `Inconclusive` | `Inconclusive` — insufficient evidence to narrow the window |
| `4` | `InvalidInput` | Invalid input (bad flags, invalid boundaries, etc.) |

## Queue exit codes

| Exit | Meaning |
|------|---------|
| `0` | Diagnosis recovered the remaining queue or verification passed |
| `1` | Refused, recovery failed, verification failed or stale evidence |
| `2` | Execution error such as a missing input file |
| `3` | No action or inconclusive outcome, including a fully passing reconstructed head |
| `4` | Invalid arguments, manifest, report or plan |

Check the JSON outcome as well as the exit status. A refusal is a completed
investigation with a report. A command error can leave no new output.
Interrupted noninteractive Linux probes can exit `130` in either mode.

## Usage in CI

Capture the search status explicitly so this also works under `set -e`.

```bash
status=0
faultline-rs --good v1.0 --bad main --cmd "cargo test" || status=$?
case $status in
  0) echo "Adjacent passing and failing commits found" ;;
  1) echo "Suspect window identified — manual review needed" ;;
  2) echo "Execution error — check logs" ;;
  3) echo "Inconclusive — increase --max-probes or improve predicate" ;;
  4) echo "Invalid input — check arguments" ;;
  *) echo "Interrupted or unexpected exit $status" ;;
esac
exit "$status"
```

## Predicate exit codes

These are the exit codes your predicate command should return. They are distinct from the CLI exit codes above.

| Exit code | Classification | Meaning |
|-----------|---------------|---------|
| `0` | Pass | Revision is good |
| `125` | Skip | Revision is untestable |
| Other normal nonzero exit | Fail | The command failed at this revision |
| Timeout or signal termination | Indeterminate | No reliable command result |

See the [Predicate Contract](predicate-contract.md) for details.
