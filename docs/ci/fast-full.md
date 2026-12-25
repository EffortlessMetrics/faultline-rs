# Fast and full CI maintenance

## Scope and plan

Fast runs on every push and Full on every pull request, both on Linux only.
Cancel superseded runs for the same workflow and branch/PR, cap jobs at 20
minutes, and grant only read access to repository contents. Cache the three Full
workflow CLI tools by platform and exact version; verify their versions even
after a cache hit.

`cargo xtask ci-fast` runs formatting, clippy, the three policy gates, and the
test suite without `xtask`'s own tests. `cargo xtask ci-full` runs the same
static gates, then every workspace test once through `cargo insta test`, then
the schema drift and scenario atlas checks. It does not call `ci-fast`, so the
suite is not repeated. Before `ci-full`, the Full workflow runs the release
workflow and merge-queue adapter tests and `cargo xtask release-compat`; after
it, the RIPR evidence commands.

This is separate from the late-qualification pilot in PR #71: it does not
change admission, required checks, labels, release workflows, or merge policy.

## Evidence and cost boundary

In [Full run 38853135607](https://github.com/EffortlessMetrics/faultline-rs/actions/runs/38853135607),
installing cargo-insta took 45 seconds and installing ripr took 112 seconds,
while `cargo xtask ci-full` took 72 seconds. That run predates the pinned
cargo-semver-checks install and the single-pass test suite. Reusing their exact binaries avoids
those source builds on a cache hit. A cache miss still installs all three tools with
`--locked`; version checks fail closed if the restored tool is unexpected.
This does not claim a measured post-change runtime or dollar saving.

The Rust build cache remains independent of the CLI tool cache. The tool cache
contains only `cargo-insta`, `cargo-semver-checks`, and `ripr`, not credentials or unrelated Cargo tools.
Change the pinned version variables when intentionally updating a tool;
they are also part of the cache key. RIPR version updates must retain the
schema review described in the workflow.

## Verification and rollback

CI Fast checks all workflows with jactionlint 2.5.0 before installing the Rust
toolchain. It uses the correctness profile with online checks disabled, and
does not add another workflow, runner allocation, trigger, or required status.
The action is pinned to the release commit. The embedded ShellCheck and
Pyflakes integrations are explicitly disabled for this initial semantic gate;
their availability on a machine must not silently change the check's scope.
This does not remove any existing shell or Python checks.

Run the same gate locally from the repository root, without adding a project
Python dependency:

```sh
uvx --from jactionlint==2.5.0 jactionlint --config-file .github/jactionlint.yaml --profile correctness --no-online --shellcheck= --pyflakes=
```

CI and the local command explicitly select the committed config. This prevents
user-global rule suppressions from changing the result and fails closed if the
repository config is missing. Intentional inline repository exceptions still
apply; the command does not disable ignore handling wholesale.

The `github-script-syntax` check requires Node.js 20 or newer on PATH. Without
it, jactionlint reports that the check was skipped; report that coverage limit
rather than claiming embedded JavaScript syntax was checked. No Node runtime
installation or new runtime-dependent gate is introduced here.

An existing `uv tool install jactionlint` installation can also run the command
directly after checking `jactionlint --version`; use the pinned `uvx` command
for exact CI parity. A generic YAML parser is not a substitute for the workflow
semantic check. If the command is not on PATH, use the uv invocation rather
than reporting workflow lint as unavailable.

Run `cargo xtask ci-full` for the repository contract floor. Hosted
runs establish cache restoration, concurrency, and Linux execution behavior.
The jactionlint step can be reverted independently of the Fast/Full cache
changes; neither changes persisted application data or artifact schemas.
