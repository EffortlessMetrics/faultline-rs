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
- terminated by a signal, with no exit code => indeterminate

When a shell runs the predicate and a command inside it is killed by a signal,
the shell usually exits with 128 plus the signal number. That is an ordinary
non-zero exit code, so it counts as a failure.

### PowerShell

With `--shell powershell`, the exit code of a failed native command is passed on
when it is the last command. A script whose last statement fails without a
native exit code exits 1. An explicit `exit N` is the most reliable form. If a
native command returned 125 and a later cmdlet fails, the result can read as a
skip.

The command recorded in the report does not include this exit handling. Running
the recorded `powershell -Command` line by hand can therefore show 1 where
Faultline saw another code, such as 125. Scripts from `reproduce --shell` do
include it.

## Working directory and checkout

Each predicate runs at the root of a fresh, detached Git worktree of the commit
being tested, not in your own checkout. The worktree is created under
`.faultline/scratch/` in your repository and removed after the probe.

- It contains only the files tracked at that commit. Untracked and ignored files
  are absent, including build output, installed dependencies and `.env` files.
- A script that is not committed at every tested commit must live outside the
  repository. Pass its absolute path, for example
  `--program "$HOME/test-with-skip.sh"`.
- Sparse-checkout settings are ignored, so the whole commit is present.
- The repository's `post-checkout` hook does not run. Put any setup it does into
  the predicate.
- Submodules are not populated. Faultline prints a warning when a tested commit
  has them. A predicate that needs submodules must initialize them itself:

  ```bash
  (git submodule update --init --recursive || exit 125) && cargo test
  ```

  This may use the network, and it writes submodule entries to the repository's
  shared Git configuration.
- On Windows, `cmd` predicates are refused when the repository is on a network
  path, because cmd.exe cannot start there. Use `--shell powershell` or a clone
  on a local drive.

### Files from parent directories

The worktree is inside your repository, so tools that search parent directories
can find files in your current checkout, including uncommitted ones, when the
tested commit has no copy of its own. Examples are Cargo configuration and
workspace discovery, `rust-toolchain` files, `node_modules` and pytest
configuration. This can make a valid good commit fail or move the reported
first-bad commit.

If this affects your project, test a clone that has no files checked out:

```bash
git clone --no-checkout /path/to/repo /path/outside/the/repo
faultline-rs --repo /path/outside/the/repo --good GOOD_SHA --bad BAD_SHA --cmd "cargo test"
```

Pass commit SHAs, because local branch names of the original repository may not
exist in the clone. Do not check out a commit in the clone: its files would then
be found in the same way. Owner hints from CODEOWNERS are not available in such a
clone, because that file is read from the checked-out tree.

## Environment

Predicates inherit your environment, except for the variables that bind Git to
one repository. These are the ones listed by `git rev-parse --local-env-vars`,
such as `GIT_DIR`, `GIT_WORK_TREE` and `GIT_INDEX_FILE`, but not
`GIT_CONFIG_PARAMETERS` and `GIT_CONFIG_COUNT`, which stay inherited. A variable
set with `--env KEY=VALUE` is always passed on.

## Standard input and process cleanup

On Linux, macOS and other Unix systems, predicates inherit standard input. On
Windows, standard input is empty. A predicate that reads standard input consumes
what the caller supplied, for example the rest of a file in a `while read` loop.
Redirect it from `/dev/null` if that matters. Scripts from `reproduce --shell`
always do.

On Linux, Faultline uses an owned process group for timeout and interrupt cleanup
when stdin is not a terminal. This covers descendants that stay in the group. The
remaining group members are also stopped after the predicate exits normally.
SIGINT, SIGTERM and SIGHUP sent to Faultline stop the running predicate's group
during localization, `queue diagnose` and `queue verify`. Faultline then writes no
result artifact and exits with 128 plus the signal number (130, 143 or 129). A
SIGHUP that was already ignored when Faultline started, as under `nohup`, stays
ignored and the run continues.

With terminal stdin on Linux, predicates keep the inherited foreground group so
they can read input and receive terminal Ctrl-C normally. A timeout then kills
only the direct child. macOS and other Unix systems always behave this way:
commands started by the predicate can keep running after a timeout.

On Linux, use redirected stdin for a noninteractive run that needs group cleanup,
for example `faultline-rs --good GOOD --bad BAD --cmd "cargo test" </dev/null`.

## Guidance

Best results come from predicates that are:
- deterministic
- local
- isolated from external mutable services
- narrow enough to evaluate quickly

When the predicate is noisy, `faultline` will reduce confidence and may return a suspect window instead of an exact first-bad commit.

## Timeouts and cleanup

`timeout_seconds` is the predicate's execution deadline. When it expires, the
probe adapter kills the processes it owns on that platform and then performs
bounded cleanup. The cleanup time is separate from the execution deadline and is
never folded into it.

| Platform | Killed on timeout | Cleanup limits |
|----------|-------------------|----------------|
| Linux, stdin not a terminal | The owned process group | 5 seconds to reap the predicate; output is drained for at most 1 second once it is reaped |
| Linux with terminal stdin, macOS, other Unix | The direct child only | 5 seconds to reap it; output is drained for at most 2 seconds |
| Windows | The whole process tree, through a kill-on-close Job Object assigned before the predicate starts running | As above, plus at most 10 seconds for `taskkill /T` when Job Object setup failed; that fallback covers timeouts only |

On Linux, a descendant that leaves the group with `setsid` is outside the
guarantee. If it still holds the output open, the timeout is recorded as
indeterminate and the captured output is marked `[truncated]`. If the predicate
cannot be reaped within 5 seconds in the owned-group case, the run stops with an
error instead.

`ProbeObservation.duration_ms` reports total wall-clock time for the probe
call, including cleanup after a timeout. For compute economics, a timeout
observation's duration is therefore an upper bound on the predicate's own
execution time.
