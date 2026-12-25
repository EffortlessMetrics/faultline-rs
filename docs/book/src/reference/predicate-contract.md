# Predicate Contract

The predicate is the command that faultline runs at each candidate revision to determine whether the regression is present. It must follow a strict exit code contract.

For the full contract, see [`docs/predicate-contract.md`](https://github.com/EffortlessMetrics/faultline-rs/blob/main/docs/predicate-contract.md) in the repository.

## Exit classification

| Exit code | Classification | Meaning |
|-----------|---------------|---------|
| `0` | Pass | The predicate succeeded — this revision is good |
| `125` | Skip | The revision is untestable (e.g., won't compile, missing dependency) |
| Any other non-zero | Fail | The predicate failed — this revision exhibits the regression |
| Timeout | Indeterminate | The predicate did not complete within `--timeout-seconds` |
| None (terminated by a signal) | Indeterminate | The predicate process ended without an exit code |

With `--shell powershell`, end the script with an explicit `exit N` to be sure of the code Faultline sees.

## Required behavior

The predicate must express exactly one of the four classifications above. Faultline determines the classification from the process exit code and timeout status.

## Where predicates run

Each predicate runs at the root of a fresh, detached Git worktree of the commit being tested, not in your own checkout. The worktree is created under `.faultline/scratch/` in your repository.

- Only files tracked at that commit are present. Untracked and ignored files, such as build output, installed dependencies and `.env` files, are absent.
- A script that is not committed at every tested commit must live outside the repository and be named by its absolute path.
- Submodules are not populated, and the `post-checkout` hook does not run. If the predicate needs submodules, start it with `(git submodule update --init --recursive || exit 125) && <test>`. This may use the network, and it writes submodule entries to the repository's shared Git configuration.
- Tools that search parent directories, such as Cargo, rustup, Node.js and pytest, can find files in your current checkout when the tested commit has no copy of its own. To rule this out, run `git clone --no-checkout <repo> <dir outside the repo>`, then use `--repo <dir>` with commit SHAs. CODEOWNERS owner hints are not available there.
- On Windows, `cmd` predicates are refused for repositories on a network path. Use `--shell powershell` or a clone on a local drive.
- Predicates inherit your environment except for variables that bind Git to one repository, such as `GIT_DIR` and `GIT_INDEX_FILE`. Variables set with `--env` are always passed on.
- Predicates inherit standard input on Linux, macOS and other Unix systems. On Windows, standard input is empty.

After a timeout, Faultline kills the whole process tree on Windows, and the predicate's process group on Linux when standard input is not a terminal. In a Linux terminal session, and on macOS and other Unix systems, it kills only the direct child, so commands started by the predicate can keep running.

## Guidance for writing predicates

Best results come from predicates that are:

- **Deterministic** — same revision always produces the same result
- **Local** — no dependency on external mutable services (databases, APIs)
- **Isolated** — no side effects that persist between runs
- **Narrow** — test only the specific behavior under investigation, not the entire test suite

When the predicate is noisy (non-deterministic), faultline will reduce confidence and may return a `SuspectWindow` instead of an exact `FirstBad` commit.

## Examples

A simple test predicate:

```bash
faultline-rs --good v1.0 --bad main --cmd "cargo test --lib my_module"
```

A build predicate:

```bash
faultline-rs --good v1.0 --bad main --cmd "cargo build" --kind build
```

A predicate that skips revisions missing a file. Keep the script outside the repository, because most of the tested commits do not contain it, and make it executable:

```bash
#!/bin/bash
# $HOME/test-with-skip.sh
if [ ! -f src/feature.rs ]; then
    exit 125  # skip — file doesn't exist yet
fi
cargo test --lib feature_tests
```

```bash
faultline-rs --good v1.0 --bad main --program "$HOME/test-with-skip.sh"
```
