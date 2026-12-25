# Releasing faultline-rs

The [0.2.0 controller](https://github.com/EffortlessMetrics/faultline-rs/issues/124)
records scope, publication authority and live status. Check the controller,
current reviewers, open PRs, workflow runs, remote tags and registry before
acting. Leave the [production shadow pilot](https://github.com/EffortlessMetrics/faultline-rs/issues/121)
disabled. A qualification run alone never authorizes publication.

## Fresh 0.2.0 release plan

The [plan](.github/release-0.2.0.json) takes all 15 public packages from
one reviewed source commit. There are no earlier-version anchors. In the
controller's dependency order the packages are

1. `faultline-codes`
2. `faultline-types`
3. `faultline-localization`
4. `faultline-junit`
5. `faultline-loader`
6. `faultline-surface`
7. `faultline-ports`
8. `faultline-app`
9. `faultline-queue`
10. `faultline-git`
11. `faultline-probe-exec`
12. `faultline-store`
13. `faultline-render`
14. `faultline-sarif`
15. `faultline-rs`

Keep `faultline-fixtures`, `faultline-qual` and `xtask` private. The release
helper rejects private members in the plan and qualified archives.

## Release Check

Use a clean checkout and [the contributor setup](BUILDING.md). Qualify Rust
1.93.0 (MSRV), the 1.93.1 release toolchain and the stable toolchain used by
PR CI. Use the tool versions in [CI Full](.github/workflows/ci-full.yml) and
[Release Check](.github/workflows/release.yml) for their respective checks.

```bash
cargo fmt --all -- --check
cargo xtask ci-fast
cargo xtask ci-full
cargo xtask smoke
cargo xtask docs-check
cargo xtask release-compat
cargo xtask release-check
python3 .github/tests/test_release_workflow.py
python3 -m unittest discover -s tools/merge_queue/tests -p 'test_*.py'
python3 -m unittest discover -s tools/sdlc/tests -p 'test_*.py'
uvx --from jactionlint==2.5.0 jactionlint --config-file .github/jactionlint.yaml --profile correctness --no-online --shellcheck= --pyflakes=
```

- `ci-full` checks the policy gates, tests, goldens, generated schemas and
  scenario atlas. Confirm the book builds and verify its install command
  against the version in the workspace. Keep the [changelog](CHANGELOG.md)
  dated and review any changes to public output or CLI behavior.
- `release-compat` checks `faultline-types`, `faultline-codes` and
  `faultline-ports` against the registry. The 0.2.0 minor bump is a pre-1.0
  compatibility boundary. `release-check` also runs `cargo deny check` and
  `cargo audit`. Resolve failures under [maintainer policy](MAINTAINERS.md).
  Property test failures require human review.
- Run the [operational matrix](docs/sdlc/operational-qualification.md) on
  native Windows and Linux under WSL. Exercise the actual binary against
  real Git fixtures, including [queue diagnosis and verification](docs/sdlc/merge-queue-recovery.md#try-it-in-a-temporary-repository).
  Check refusals, exit codes, schema conformance, reuse and forced rechecks.

## Qualify the exact source

1. Obtain independent review of the exact PR head. Follow the normal reviewed
   PR route and wait for required checks, CI Fast, CI Full and Release Check
   on the relevant refs. A push to `release/**` or `main` runs qualification
   without publication. Confirm the final merged commit and tree against
   `origin/main` in a clean checkout.
2. Download the successful main run's `crates-source-<commit>` artifact.
   Reconcile its digest, `release-receipts.json`, `package-file-lists.json`
   and 15 archives against that commit. Check the sole gzip stream, VCS
   provenance, manifests, source files, landing copy, license, dependency
   order, internal lock closures, external registry records and SHA-256
   digests. Earlier artifacts cannot qualify a new commit.
3. Confirm the repository, version, non-yanked status and checksum of any
   occupied package using its version-specific crates.io API record. Only a
   confirmed 404 means absence. Stop on any identity conflict. Freeze the
   source after review. Even a docs-only commit changes archive provenance.

To reproduce the workflow's credential-free package steps on Linux, use
Rust 1.93.1 at the clean source commit with a local `target/` and no registry
credentials. Run Python normally with assertions enabled.

```bash
export CARGO_BUILD_JOBS=1 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
python3 .github/scripts/release.py isolate
python3 .github/scripts/release.py anchors
python3 .github/scripts/release.py package
python3 .github/scripts/release.py dry-run
RELEASE_SOURCE_SHA="$(git rev-parse HEAD)" python3 .github/scripts/release.py inspect
python3 .github/scripts/release.py preflight
```

The helper preserves a previous package cache separately. The anchors step
has no downloads for 0.2.0. Normal build verification stays enabled for the
multi-package build and dry-run. Inspect the resulting files under
`target/package/`. A dry-run warning about an occupied version cannot establish
its identity.

## Tag and publish

Only the authorized release operator may proceed after recording the reviewed
source, successful checks, independent artifact verification and current
registry state. Confirm that the tag is absent locally and remotely, that no
publication is underway and that `HEAD` is still the exact qualified tip of
`origin/main`. Create one annotated tag on that commit and push only its ref.

```bash
git tag -a faultline-rs-v0.2.0 "$qualified_commit" -m "faultline-rs 0.2.0"
git push origin refs/tags/faultline-rs-v0.2.0
```

Record the tag object, peeled commit and tree, and workflow run. The push
triggers [Release Check](.github/workflows/release.yml). The workflow
repeats qualification. It validates the annotated tag locally and remotely,
the workspace version, checkout and workflow SHA, tree and main ancestry.
The operator remains responsible for authority, approval and exact tip
selection. Publication runs share a concurrency group. Branch runs use
separate groups. Manual dispatch cannot publish.

The job uses read-only repository permissions and does not persist checkout
credentials. Only the publishing step receives `CARGO_REGISTRY_TOKEN`.
The [helper](.github/scripts/release.py) removes it from the inherited
environment and passes it only to actual Cargo upload subprocesses. Keep it
out of command lines, test jobs, artifacts and logs.

The credential-free step records version status against the receipt hash.
The `registry-preflight.json` snapshot lives only in this job. A subsequent
run must reconcile prior confirmed or uncertain uploads independently.
The publishing step checks that snapshot, repeats the registry preflight and
stops on disappearance of a previously confirmed version. For each absent
version it dry-runs the single package without credentials, verifies both
temporary and canonical archive bytes against the receipt, and checks the
registry again. Only then does it upload with `--no-verify`, relying on the
earlier verified builds. Each upload must be confirmed by its exact registry
checksum. New uploads are spaced by at least 60 seconds.

## Partial success, rate limits and resume

Stop on an upload failure, uncertain confirmation, changed registry evidence,
identity mismatch or HTTP 429. Record the run, confirmed package checksums,
unknown and absent versions, and `Retry-After` when provided. Do not loop
uploads. Reconcile the immutable receipt with current registry evidence before
a reviewed rerun of the same tag. The rerun repeats qualification and skips
only exact, non-yanked matches. Never move the tag, overwrite a version,
yank packages or bump a version to hide partial publication.

## Verify the published CLI

After all 15 registry identities match, independently install outside any
workspace with a clean Cargo home and install root. Use a shell with Rust
already available and no registry credentials.

```bash
verify_dir=$(mktemp -d) || exit 1
cd "$verify_dir" || exit 1
export CARGO_HOME="$verify_dir/cargo"
cargo install faultline-rs --version =0.2.0 --registry crates-io --locked --jobs 1 --root "$verify_dir/install" || exit 1
cli="$verify_dir/install/bin/faultline-rs"
test "$("$cli" --version)" = "faultline-rs 0.2.0" || exit 1
"$cli" --help
"$cli" queue --help
export PATH="$verify_dir/install/bin:$PATH"
```

Require `faultline-rs 0.2.0` and both queue subcommands. Run the
[first investigation](docs/book/src/tutorials/first-run.md) on a known
regression. Count cold, warm and forced executions. Repeat the queue example
and change the failed commit to a different tree to confirm refusal. Validate
the JSON against [the four schemas](docs/book/src/reference/artifact-schema.md)
and record actual exit codes and command paths. Inspect the rendered README
on all 15 package pages and follow the links to the tagged documentation.

Create the GitHub Release for the existing verified tag only after the registry
and executable checks pass. Include changes, limits and receipts. Reconcile
the controller and any affected issues. Keep live availability on the release
and controller so status changes never require moving the tag.

## Published 0.1.0

[PR #123](https://github.com/EffortlessMetrics/faultline-rs/pull/123) shipped
the [15-package plan](.github/release-0.1.0.json) at commit
`224fa467583899e615fd162d7e6f45642dc6fbb2`. The annotated tag
`faultline-rs-v0.1.0` has object ID `6a6000fc57ee4763355dbee11bb1f7346827bebc`.
See [#122](https://github.com/EffortlessMetrics/faultline-rs/issues/122) for
the immutable checksums and independent installation results.

## Historical 0.0.1 release

The [historical plan](.github/release-0.0.1.json) used five original packages
and nine fresh packages after the CLI naming repair. All 14 were confirmed,
including the exact registry installation of `faultline-rs`. The
[final receipt on #52](https://github.com/EffortlessMetrics/faultline-rs/issues/52#issuecomment-7714522819)
closes that campaign. Preserve both annotated tags.

| Tag | Tag object | Source commit |
|-----|------------|---------------|
| `v0.0.1` | `bd1d904ef84f6f0bc6f2b361de9bc6931bc74fa0` | `a2c59ef1cedfee120762a4e7727b62224e57a8e7` |
| `faultline-rs-v0.0.1` | `12a90fe9fc3598b8a60693a6ac11f2a938863757` | `f6d2ddf47c0ef1ae994751e15c80731d4c9c5895` |

Do not rerun the old workflow, publish the obsolete CLI name, or reuse old
archives as 0.2.0 evidence. The [original recovery record](https://github.com/EffortlessMetrics/faultline-rs/issues/52#issuecomment-6191064907)
is historical.

## Version Bump

faultline-rs uses a single workspace version in the root `Cargo.toml`:

```toml
[workspace.package]
version = "0.2.0"
```

For a subsequent release, follow these steps.

1. Update `version` in `[workspace.package]` in the root `Cargo.toml` and the internal dependency requirements in each member manifest that names a versioned `faultline-*` dependency.
2. Add or update `.github/release-<version>.json` (version, tag, anchors/empty anchors, dependency-ordered publication list) so the release controller matches the workspace version.
3. If the `AnalysisReport` schema changes, bump its `schema_version` according to the report contract. The schema version is independent of the package version.
4. Regenerate the JSON Schema if types changed.
   ```bash
   cargo xtask generate-schema
   ```
5. Run `cargo xtask ci-full` to verify nothing is broken.

### Versioning Policy

- Patch bump (`0.2.x`): bug fixes, documentation, internal refactors with no public API changes.
- Minor bump (`0.x.0`): new features, new crates, additive public API changes. For pre-1.0 crates, a `0.x.0` increment is the compatibility boundary for breaking changes: moving from `0.1.0` to `0.2.0` allows breaking changes relative to the published `0.1.0` API.
- Major bump (`x.0.0`): breaking public API changes once the crate is at `1.0.0` or later, schema incompatibilities.

Public API surface for semver purposes: `faultline-types`, `faultline-codes`, `faultline-ports`, and the CLI flag set. `cargo xtask release-compat` runs the same semver check in pull-request CI so an incompatible public API change is detected before merge.

## Binary Distribution

The crates.io package installs by compiling Rust source. Prebuilt platform binaries are not provided; binary distribution decisions are deferred until the project reaches a stable release.

When binary distribution is adopted:
- The release CI workflow will build platform binaries (Linux, macOS, Windows).
- Binaries will be attached to GitHub Releases.
- `cargo install faultline-rs` will remain the primary install path.
