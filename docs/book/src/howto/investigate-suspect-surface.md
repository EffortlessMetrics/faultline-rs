# How to Read and Act on the Suspect Surface

This guide explains how to interpret the ranked suspect surface in a faultline report and use it to focus your investigation.

## Prerequisites

- A completed faultline run with output artifacts

## Step 1: Open the suspect surface

In the HTML report (`index.html`), scroll to the **Suspect surface** section. In the JSON report (`analysis.json`), look for the `suspect_surface` array.

Each entry contains:

| Field | Description |
|-------|-------------|
| `path` | The changed file path |
| `priority_score` | Investigation priority (higher = investigate first) |
| `surface_kind` | Classification by path: `source`, `tests`, `benchmarks`, `scripts`, `workflows`, `build-script`, `docs`, `migrations`, `lockfile`, `other` |
| `change_status` | How the file changed: `Added`, `Modified`, `Deleted`, `Renamed`, `TypeChanged`, `Unknown` |
| `is_execution_surface` | Whether the file is a GitHub workflow, a `build.rs`, a `.sh` file, or anything under the top-level `scripts/` directory |
| `owner_hint` | Suggested contact: the CODEOWNERS owner or, without a CODEOWNERS file, the most frequent recent author. Can be null |

## Step 2: Understand the scoring

Scores are deterministic and additive:

- Base: 100
- Execution surface: +200
- Deleted file: +150
- Renamed file: +100
- Source file (under a `src/` directory): +50
- Test file (under a `tests/` directory): +25

A deleted workflow file scores 100 + 200 + 150 = 450. An ordinary modified source file scores 100 + 50 = 150. See [How Suspect Surface Ranking Works](../explanations/suspect-surface.md) for the exact path rules.

## Step 3: Triage from the top

Work through the list from highest to lowest score:

1. **Execution surfaces** (workflows, build scripts, shell scripts) — these change how code is built or tested, and are common sources of unexpected breakage.
2. **Deleted and renamed files** — these can break imports, references, and build configurations.
3. **Source files** — the most common regression source, but lower priority than structural changes.
4. **Test files** — rarely the cause of a regression, but worth checking if the test itself was changed.

## Step 4: Use owner hints

The `owner_hint` field tells you who to contact. If a high-priority file is owned by another team, share the report with them directly.

## Step 5: Cross-reference with the outcome

The suspect surface shows all changed files between the boundary commits. For a `FirstBad` outcome, that is the change made by the first bad commit:

```bash
git diff <last-good-commit> <first-bad-commit>
```

For a `SuspectWindow`, the files can come from several commits. List the commits in the window that touched a high-priority file:

```bash
git log --stat <lower-bound>..<upper-bound> -- <path>
```

An `Inconclusive` outcome has no boundary pair, so its suspect surface is empty.
