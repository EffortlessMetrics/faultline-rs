# Playbook: Bumping `schema_version`

This playbook covers when and how to bump the `schema_version` field in `AnalysisReport`.

## When a Bump Is Needed

Bump `schema_version` when the serialized JSON structure of `AnalysisReport` changes in a way that existing consumers would notice:

- **Adding a required field** (without `#[serde(default)]`) → bump required
- **Adding an optional field** (with `#[serde(default)]`) → bump recommended (consumers may want to detect new capabilities)
- **Removing a field** → bump required
- **Renaming a field** → bump required
- **Changing a field's type** → bump required
- **Adding a new enum variant** that appears in serialized output → bump required

If the change is purely internal (no serialization impact), no bump is needed.

## Step-by-Step

### 1. Update `ANALYSIS_REPORT_SCHEMA_VERSION` in `faultline-types`

Edit `crates/faultline-types/src/lib.rs`:

```rust
pub const ANALYSIS_REPORT_SCHEMA_VERSION: &str = "0.5.0"; // was "0.4.0"
```

`default_schema_version()` returns this constant, so there is no second place to edit.

While the schema version is `0.x`, use a minor bump for every contract change. From `1.0.0`, use a minor bump for additive changes and a major bump for breaking changes. The schema version is independent of the package version.

### 2. Regenerate the JSON Schema

```bash
cargo xtask generate-schema
```

This updates `schemas/analysis-report.schema.json` (and the queue schemas) from the Rust types via `schemars`. CI will fail with `"schema drift detected"` if you skip this.

### 3. Update Golden Snapshots

Run the tests to see which snapshots changed:

```bash
cargo test -p faultline-render
cargo test -p faultline-rs
```

Review and accept the changes:

```bash
cargo insta review
```

Commit the updated `.snap` files alongside your code change.

### 4. Update Export Adapters

Check if the schema change affects serialized output consumed by export adapters:

- `faultline-sarif` — maps the outcome, changed paths, and suspect surface to SARIF results. Its tool version is the package version, so a schema bump alone does not change SARIF output
- `faultline-junit` — may reference report fields in `system-out` or properties

Run their tests:

```bash
cargo test -p faultline-sarif
cargo test -p faultline-junit
```

### 5. Ensure Backward Compatibility

`AnalysisReport` is not deserialized directly. It is marked `#[serde(from = "RecordedReport")]`, so JSON is read into the private `RecordedReport` struct in the same file and then converted. Add a new field in three places in `crates/faultline-types/src/lib.rs`:

1. `AnalysisReport`, with `#[serde(default)]` so that the generated JSON Schema marks the field as optional:

   ```rust
   #[serde(default)]
   pub new_field: Vec<NewType>,
   ```

2. `RecordedReport`, also with `#[serde(default)]`. This attribute is the one that lets older JSON files (with the previous `schema_version`) load without the field:

   ```rust
   #[serde(default)]
   new_field: Vec<NewType>,
   ```

3. `impl From<RecordedReport> for AnalysisReport`, which copies each field by name:

   ```rust
   new_field: recorded.new_field,
   ```

`LocalizationOutcome` is read the same way through the private `RecordedOutcome` enum, so a new or changed outcome variant must be updated there and in the same `From` implementation.

The `schema_evolution_old_version_deserializes_with_defaults` test in `faultline-types` checks backward compatibility: it loads an old-version report into the current struct.

### 6. Update Documentation

If the schema change is significant, update:
- `docs/book/src/reference/artifact-schema.md` — artifact schema reference
- `AGENTS.md` — if the change affects the artifact contracts section

### 7. Run Full CI

```bash
cargo xtask ci-full
```

This runs formatting, linting, policy gates, tests with snapshot detection, schema drift detection, and the scenario atlas check.

## Checklist

- [ ] `ANALYSIS_REPORT_SCHEMA_VERSION` updated in `faultline-types`
- [ ] `cargo xtask generate-schema` run
- [ ] Golden snapshots reviewed and accepted (`cargo insta review`)
- [ ] Export adapters tested (`faultline-sarif`, `faultline-junit`)
- [ ] New fields added to `AnalysisReport`, `RecordedReport` (both with `#[serde(default)]`), and `From<RecordedReport>`
- [ ] `cargo xtask ci-full` passes

## Cross-References

| Document | Purpose |
|----------|---------|
| [AGENTS.md — Artifact Contracts](../../AGENTS.md) | JSON Schema contract and golden test workflow |
| [RELEASE.md](../../RELEASE.md) | Version bump and release process |
| [Pattern Catalog — Artifact-First Boundary](../patterns/catalog.md) | Schema changes require explicit review |
| [Pattern Catalog — Golden Artifact Contract](../patterns/catalog.md) | Snapshot tests guard artifact stability |
