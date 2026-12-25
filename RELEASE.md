# RELEASE.md — faultline-rs Release Process

This document describes how to prepare, validate, and publish a faultline-rs release.

See [AGENTS.md](AGENTS.md) for the repo overview and [MAINTAINERS.md](MAINTAINERS.md) for who approves releases.

## Release 0.1.0

The plan is [`.github/release-0.1.0.json`](.github/release-0.1.0.json). It
publishes 15 packages from one source commit, in this order:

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

`faultline-queue` is new in 0.1.0. The other 14 packages already exist on
crates.io at `0.0.1`. The `faultline-rs` package is built from
`crates/faultline-cli`. `faultline-fixtures`, `faultline-qual` and `xtask` are
private (`publish = false`), and the release controller rejects them.

Qualification, upload and verification run in [`release.yml`](.github/workflows/release.yml), the
"Release Check" workflow, through
[`release.py`](.github/scripts/release.py). Do not run `cargo publish` by hand.

### 1. Prepare the release commit

1. Complete the [pre-release checklist](#pre-release-checklist) up to the changelog date.
2. As the last change, replace `Unreleased` with the release date in the
   `## 0.1.0` heading of `CHANGELOG.md`.
3. Merge to `main`. The release commit must be on `main`.
4. Wait for Release Check to pass on that exact `main` commit. Branch runs do
   everything except the registry reconciliation, upload and installation steps.
   They store the 15 archives and `release-receipts.json` in the
   `crates-source-<commit>` artifact.
5. Obtain an independent source review of that commit and explicit maintainer
   approval to publish. A receipt for an earlier commit does not qualify a later
   one.
6. Confirm that the repository secret `CARGO_REGISTRY_TOKEN` is valid and can
   publish both new crates and updates. `faultline-queue` needs the permission for
   new crates.

### 2. Tag and publish

Pushing the tag starts publication. The tag must be annotated; the workflow
rejects a lightweight tag.

```bash
git fetch origin
release_commit=FULL_QUALIFIED_MAIN_COMMIT
git merge-base --is-ancestor "$release_commit" origin/main
git tag -a faultline-rs-v0.1.0 -m "faultline-rs v0.1.0" "$release_commit"
git push origin refs/tags/faultline-rs-v0.1.0
```

Stop if the `merge-base` command fails. Push only this tag, not `--tags`.

The tag run repeats the whole qualification described under
[what Release Check does](#what-release-check-does), then uploads. The job limit is
120 minutes. For each package in plan order it:

1. Skips the version if crates.io already has it with the qualified checksum, and
   stops if the checksum differs.
2. Waits until at least 60 seconds have passed since the previous upload in this run.
3. Dry-runs that package without credentials and checks that the archive is
   byte-identical to the qualified one.
4. Uploads with `--no-verify`. The archive was already built during
   qualification, so no build script sees the token.
5. Reads the version back from crates.io and compares the checksum before
   continuing.

### 3. Resume after a partial publication

Publication is not a transaction. The run stops at the first failed upload,
unconfirmed version, checksum mismatch or HTTP 429 from the registry API. It does
not retry. Packages already uploaded stay published.

1. Read the failed step's log. Note the last `Confirmed qualified publication`
   line and any `Retry-After` value.
2. Compare crates.io with the run's `release-receipts.json`, using the command in
   the next section.
3. If every published version matches and the cause is temporary (a rate limit, a
   network failure or a slow registry response), wait and then rerun the failed
   job of the same tag run in GitHub Actions. It qualifies the same commit again,
   skips the versions that match and continues with the rest.
4. If a published checksum does not match, or the source itself must change, stop
   and escalate. The remaining packages cannot be published as 0.1.0 from another
   commit, because the matching versions are tied to this one. The fix is a new
   version.

Never move or recreate the tag, yank versions to hide a partial result, or upload
the remaining packages by hand.

### 4. Verify

The tag run finishes by checking that all 15 versions are present, not yanked and
have the qualified checksums. It then installs `faultline-rs` from crates.io into
an empty directory and checks `--help` and `--version`. The release is complete
only when that run is green.

To repeat the registry check by hand, download the `crates-source-<commit>`
artifact of the tag run and run this where `release-receipts.json` is. It needs
`curl` and `jq` and must print 15 `ok` lines:

```bash
jq -r '.packages[] | "\(.name) \(.version) \(.sha256)"' release-receipts.json |
while read -r name version expected; do
  actual=$(curl -fsS -A "faultline-rs-release-check" \
    "https://crates.io/api/v1/crates/$name/$version" </dev/null | jq -r '.version.checksum')
  if [ "$actual" = "$expected" ]; then echo "ok $name"; else echo "MISMATCH $name"; fi
  sleep 1
done
```

Then install into an empty directory:

```bash
cargo install faultline-rs --version 0.1.0 --locked --root "$(mktemp -d)"
```

Run the `bin/faultline-rs` it reports with `--version`. The output must be
`faultline-rs 0.1.0`. Keep the release issue open until both checks pass.

Later pushes to `main` still run Release Check but do not compare registry
checksums: each archive records its commit, so a later commit cannot match a
published version.

## What Release Check does

Pushes to `main` and `release/**` run steps 1 to 8 and upload the artifact in
step 10. Only a tag listed in `release.yml` and matching the workspace version's
plan also runs step 9 and publishes.

1. Run the release contract tests.
2. Check that the checkout is clean, the plan matches the workspace (exact
   package set, versions and dependency order), and, for a tag, that it is
   annotated, identical on the remote, points at the checked-out commit and is on
   `main`.
3. Run `cargo xtask release-check`.
4. Move any existing `target/package` aside. The workflow caches registry indexes,
   downloaded archives and release tools, never unpacked registry sources or
   workspace build output, which Cargo would reuse by version alone.
5. Fetch the plan's previously published archives. The 0.1.0 plan has none.
6. Build every package in the plan from its archive, then dry-run publication.
   Neither has publishing credentials.
7. Inspect every archive: file list, source bytes, manifest, README, license and
   commit must match the checked-out source, and the dry-run archive must be
   identical to the built one.
8. Check that the `faultline-*` entries in each packaged `Cargo.lock` are complete
   and carry the checksums of the archives in this run. Write
   `release-receipts.json`.
9. On a publishing run, check that every version already on crates.io has the
   qualified checksum.
10. Upload the archives and receipts as an artifact.

A dry-run warning that a version already exists proves nothing about its content;
the archive and registry checksum checks do. A passing dry-run does not replace
tests, lint or compatibility checks.

Tag runs share one concurrency group and are never cancelled by a new push. The
`CARGO_REGISTRY_TOKEN` secret is bound only to the publishing step. The helper
removes it from the inherited environment and passes it only to the `cargo
publish` upload processes. GitHub permissions are `contents: read`, and checkout
credentials are not persisted.

Creating the tag is the release operator's statement that review and approval are
complete. The workflow proves that tag, source, version and archives match; it
does not check the approval, and it does not protect against someone with write
access replacing the workflow.

## Pre-Release Checklist

- [ ] All tests pass: `cargo xtask ci-full`
- [ ] `cargo test --workspace --locked` passes on a Windows machine. All CI jobs run on Linux, so CI does not exercise the Windows code. macOS is not tested.
- [ ] Version bumped in workspace `Cargo.toml` and internal dependency requirements
- [ ] Release plan present and its tag listed in `release.yml`
- [ ] Install command in `README.md` and the first-run guide names the new version
- [ ] `schema_version` updated if schema changed
- [ ] JSON Schemas regenerated if types changed: `cargo xtask generate-schema`
- [ ] Golden snapshots updated: `cargo insta review`
- [ ] Changelog complete, including breaking changes
- [ ] Release check passes: `cargo xtask release-check`
- [ ] Changelog date set, as the last commit before tagging
- [ ] Release Check passes on the exact `main` commit to be tagged
- [ ] Annotated `faultline-rs-v<version>` tag created on that commit and pushed

## Preparing any release

### Version Bump

faultline-rs uses a single workspace version in the root `Cargo.toml`:

```toml
[workspace.package]
version = "0.1.0"
```

To bump the version:

1. Update `version` in `[workspace.package]` in the root `Cargo.toml` and the internal dependency requirements in each member manifest that names a versioned `faultline-*` dependency.
2. Add or update `.github/release-<version>.json` (version, tag, `published_source: null`, empty `published`, dependency-ordered `publish_order` and a 60-second interval) so the release controller matches the workspace version, and add `faultline-rs-v<version>` to `on.push.tags` in `.github/workflows/release.yml`. A tag missing from that list starts no Release Check; `python3 .github/tests/test_release_workflow.py` compares the list with the plans.
3. If the `AnalysisReport` schema changes, bump its `schema_version` according to the report contract. The schema version is independent of the package version.
4. Regenerate the JSON Schema if types changed:
   ```bash
   cargo xtask generate-schema
   ```
5. Update the pinned install command in `README.md` and `docs/book/src/tutorials/first-run.md`, then regenerate `docs/book/book`. `README.md` is packaged into every crate and cannot be changed after upload. The release contract test checks the pin.
6. Run `cargo xtask ci-full` to verify nothing is broken.

#### Versioning Policy

- Patch bump (`0.1.x`): bug fixes, documentation, internal refactors with no public API changes.
- Minor bump (`0.x.0`): new features, new crates, additive public API changes. For pre-1.0 crates, a `0.x.0` increment is the compatibility boundary for breaking changes: moving from `0.0.1` to `0.1.0` allows breaking changes relative to the published `0.0.1` API.
- Major bump (`x.0.0`): breaking public API changes once the crate is at `1.0.0` or later, schema incompatibilities.

Public API surface for semver purposes: `faultline-types`, `faultline-codes`, `faultline-ports`, and the CLI flag set. `cargo xtask release-compat` runs the same semver check in pull-request CI so an incompatible public API change is detected before merge, not only on `main`.

### Changelog Update

1. Collect changes in `CHANGELOG.md` under `## <version> — Unreleased`.
2. Group them under: Added, Changed, Fixed, Removed. List breaking changes first.
3. Reference relevant PRs or commits.
4. Replace `Unreleased` with the release date as the last step before tagging. The
   date change is a commit like any other, so it must be merged and qualified
   before the tag is created on it.

### Release Check

Run the full supply-chain and compatibility validation:

```bash
cargo xtask release-check
# or
just release-check
```

This executes in sequence:

1. `cargo deny check` — license compliance, advisory database, banned crates, yanked dependencies. Policy is defined in `deny.toml`.
2. `cargo audit` — known vulnerability scan against the RustSec advisory database.
3. `cargo semver-checks` — public API compatibility verification for `faultline-types`, `faultline-codes`, and `faultline-ports`.

All three must pass before tagging. The compatibility check uses the latest
version on crates.io as its baseline. CI runs the same command through
`release.yml`, and pull requests run the third check as `cargo xtask
release-compat`.

#### Resolving Failures

| Check | Failure | Resolution |
|-------|---------|------------|
| `cargo deny` — banned license | A dependency uses a license not in the allow list | Replace the dependency or add the license to `deny.toml` with maintainer approval |
| `cargo deny` — advisory | A dependency has a known vulnerability | Update the dependency or apply a patch |
| `cargo deny` — yanked | A dependency version has been yanked | Update to a non-yanked version |
| `cargo audit` | Known vulnerability | Update the affected dependency |
| `cargo semver-checks` | Breaking API change | Bump the major/minor version or revert the breaking change |

## Binary Distribution

The crates.io package installs by compiling Rust source. Prebuilt platform binaries are not provided; binary distribution decisions are deferred until the project reaches a stable release.

When binary distribution is adopted:
- The release CI workflow will build platform binaries (Linux, macOS, Windows).
- Binaries will be attached to GitHub Releases.
- `cargo install faultline-rs` will remain the primary install path.

## Historical: 0.0.1 (completed, do not follow)

Release 0.0.1 is complete. All fourteen of its crates are on crates.io: the CLI
`faultline-rs` and thirteen supporting libraries. `faultline-queue` did not exist
yet. This section is kept as a record.

It was published in two parts. The first upload, from the `v0.0.1` tag, stopped on
a crates.io rate limit after `faultline-codes`, `faultline-types`,
`faultline-junit`, `faultline-loader` and `faultline-localization`. See the
[partial-publication receipt](https://github.com/EffortlessMetrics/faultline-rs/issues/52#issuecomment-6191584145).
The public CLI package and executable were then renamed from `faultline-cli` to
`faultline-rs`, and the other nine crates were published from the corrected source:
`faultline-surface`, `faultline-ports`, `faultline-app`, `faultline-git`,
`faultline-probe-exec`, `faultline-store`, `faultline-render`, `faultline-sarif`
and `faultline-rs`. The five earlier crates keep the README of the earlier source.

Two annotated tags belong to this release. Never move or delete them:

| Tag | Tag object | Commit |
|-----|------------|--------|
| `v0.0.1` | `bd1d904ef84f6f0bc6f2b361de9bc6931bc74fa0` | `a2c59ef1cedfee120762a4e7727b62224e57a8e7` |
| `faultline-rs-v0.0.1` | `12a90fe9fc3598b8a60693a6ac11f2a938863757` | `f6d2ddf47c0ef1ae994751e15c80731d4c9c5895` |

The [0.0.1 plan](.github/release-0.0.1.json) records the five original checksums.
`release.py` and its tests still validate that plan, including the five anchors and
the nine-package order. The old recovery dispatch has been removed. Do not rerun
workflow runs from that release: they execute the old controller. The first
failure is described in
[release tracking](https://github.com/EffortlessMetrics/faultline-rs/issues/52#issuecomment-6191064907).

There was no crates.io baseline for 0.0.1, so its compatibility check compared the
public crates with a source revision:
`cargo xtask release-check --baseline-rev 9f6cba2cbd6ac381d732ebdd4f226704ec716217`.
`release.yml` uses that flag only when the workspace version is `0.0.1`. Later
releases omit it.

## Cross-References

| Document | Purpose |
|----------|---------|
| [AGENTS.md](AGENTS.md) | Repo overview, artifact contracts, escalation rules |
| [TESTING.md](TESTING.md) | Verification matrix, CI tiers, golden artifact workflow |
| [MAINTAINERS.md](MAINTAINERS.md) | Who approves releases, escalation path |
| [docs/verification-matrix.md](docs/verification-matrix.md) | Per-crate verification techniques |
| [docs/patterns/catalog.md](docs/patterns/catalog.md) | Artifact-First Boundary and Golden Artifact Contract patterns |
