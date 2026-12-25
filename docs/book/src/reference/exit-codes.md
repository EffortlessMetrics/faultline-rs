# Exit Codes

Faultline uses distinct exit codes to communicate the analysis outcome to calling processes and CI systems.

## CLI exit codes

| Exit code | Operator code | Meaning |
|-----------|--------------|---------|
| `0` | `Success` | `FirstBad` — the last passing and first failing commits are adjacent |
| `1` | `SuspectWindow` | `SuspectWindow` — regression narrowed to a range with ambiguity |
| `2` | `ExecutionError` | Runtime error: I/O failure, Git error (including a revision Git cannot resolve), a predicate that cannot be started, or a run locked by another process |
| `3` | `Inconclusive` | `Inconclusive` — insufficient evidence to narrow the window |
| `4` | `InvalidInput` | Invalid input: bad flags, a good commit that does not pass, a bad commit that does not fail, or a history range that is not a single line of commits |
| `128` + signal | — | Interrupted run on Linux: `130` for SIGINT, `143` for SIGTERM, `129` for SIGHUP |

On Linux, when standard input is not a terminal, faultline handles SIGINT,
SIGTERM and SIGHUP itself: it stops the running predicate's process group, writes
no result artifact, and exits with 128 plus the signal number. Results already
recorded are kept, so repeating the command resumes the run. Under `nohup`, SIGHUP
stays ignored and the run continues. With terminal input, and on other
platforms, the default signal behavior applies.

A run that ends with code `2` or `4` or with a signal also writes no report.

## Subcommand exit codes

`reproduce`, `diff-runs`, `export-markdown`, `inspect-run`, and `bundle` exit `0`
when they complete, whatever outcome the report contains, and `4` for invalid
arguments or an ambiguous `reproduce --commit` abbreviation. Except for
`inspect-run`, they exit `2` when the report cannot be found or read, or when
`reproduce` finds no matching commit.

`inspect-run` exits `2` when the path does not exist or is not a directory. If
`report.json` is missing or cannot be parsed, it still exits `0`. A script should
use `--json` and check that `report_summary` is not null;
`report_parse_error` holds the message when `report.json` could not be read or
parsed.

`queue diagnose` and `queue verify` use the same numbers with these meanings:

| Exit code | `queue diagnose` | `queue verify` |
|-----------|------------------|----------------|
| `0` | A recovery plan was proposed and the rebuilt queue passed | The plan was verified |
| `1` | Recovery was refused, failed, or the evidence is stale | Verification failed or the evidence is stale |
| `2` | Execution error | Execution error, including an exhausted probe budget |
| `3` | No action needed, or the diagnosis is inconclusive | Not used |
| `4` | Invalid manifest or arguments | Invalid manifest, plan, or arguments |
| `128` + signal | Interrupted, as above | Interrupted, as above |

## Usage in CI

You can use exit codes to drive CI behavior:

```bash
faultline-rs --good v1.0 --bad main --cmd "cargo test"
case $? in
  0) echo "First bad commit found" ;;
  1) echo "Suspect window identified — manual review needed" ;;
  2) echo "Execution error — check logs" ;;
  3) echo "Inconclusive — increase --max-probes or improve predicate" ;;
  4) echo "Invalid input — check arguments and boundary commits" ;;
  129|130|143) echo "Interrupted" ;;
esac
```

## Predicate exit codes

These are the exit codes your predicate command should return. They are distinct from the CLI exit codes above.

| Exit code | Classification | Meaning |
|-----------|---------------|---------|
| `0` | Pass | Revision is good |
| `125` | Skip | Revision is untestable |
| Non-zero (not 125) | Fail | Revision exhibits the regression |
| Timeout | Indeterminate | Predicate did not complete in time |
| None (killed by a signal) | Indeterminate | Predicate ended without an exit code |

See the [Predicate Contract](predicate-contract.md) for details.
