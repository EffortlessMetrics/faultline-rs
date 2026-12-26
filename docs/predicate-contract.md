# Predicate contract

## Required behavior

The predicate must express one of:
- pass
- fail
- skip
- indeterminate (timeout / operational ambiguity)

## Exit classification

- `0` => pass
- `125` => skip / untestable revision
- any other non-zero => fail
- timeout => indeterminate

## Windows shells

With `--shell powershell`, Faultline reports the exit code of the last native command, so a tool that exits `125` is recorded as a skip. End the script with an explicit `exit N` to be sure of the code Faultline sees.

`cmd` scripts run as written, including any double quotes. `cmd.exe` cannot start in a network directory, so `cmd` predicates are refused for repositories on a network path. Use `--shell powershell` or a clone on a local drive.

## Standard input and Linux cleanup

Predicates inherit standard input. On Linux, Faultline uses an owned process group
for timeout and interrupt cleanup when stdin is not a terminal. This covers
descendants that stay in the group. With terminal stdin, predicates keep the
inherited foreground group so they can read input and receive terminal Ctrl-C
normally. Terminal runs retain the existing direct-child timeout behavior.
Use redirected stdin for a noninteractive run that needs group cleanup, for
example `faultline-rs --good GOOD --bad BAD --cmd "cargo test" </dev/null`.

## Guidance

Best results come from predicates that are:
- deterministic
- local
- isolated from external mutable services
- narrow enough to evaluate quickly

When the predicate is noisy, `faultline` will reduce confidence and may return a suspect window instead of an exact first-bad commit.


## Timeouts and cleanup

`timeout_seconds` is the predicate's execution deadline. When it expires the
probe adapter kills the owned process tree and then performs bounded cleanup:
a post-exit drain grace of 2 seconds (`READER_GRACE`), a post-kill reap wait of
5 seconds (`POST_KILL_WAIT`), and on Windows a bounded `taskkill` fallback wait
of 10 seconds when Job Object setup failed. These cleanup budgets are separate
from the execution deadline and are never folded into it.

`ProbeObservation.duration_ms` reports total wall-clock time for the probe
call, including cleanup after a timeout. For compute economics, a timeout
observation's duration is therefore an upper bound on the predicate's own
execution time. Kill guarantees follow the platform contract in the crate map:
Windows uses a kill-on-close Job Object assigned before execution resumes
(with `taskkill /T` as timeouts-only fallback); Linux owns a process group
when stdin is non-terminal and signals that group after the leader exits (a
`setsid` escapee is outside that guarantee).
