# How Suspect Surface Ranking Works

This page explains the algorithm behind faultline's ranked suspect surface — how changed files are scored, sorted, and annotated with owner hints.

## The problem

When faultline identifies a regression window, the diff between the boundary commits often contains many changed files. A flat alphabetical list forces the operator to scan every file to decide where to start investigating. The suspect surface solves this by ranking files by investigation priority.

## Scoring algorithm

Each changed file receives a priority score computed from additive bonuses on a base score:

| Factor | Score |
|--------|-------|
| Base (every file) | 100 |
| Execution surface (GitHub workflow, `build.rs`, `.sh` file, or anything under top-level `scripts/`) | +200 |
| Deleted file | +150 |
| Renamed file | +100 |
| Source file (under a `src/` directory) | +50 |
| Test file (under a `tests/` directory) | +25 |

Bonuses stack. A deleted build script scores 100 (base) + 200 (execution surface) + 150 (deleted) = 450.

### Why this ordering?

The scoring reflects empirical investigation priorities:

- **Execution surfaces** change how code is built, tested, or deployed. A modified CI workflow or deleted build script can break everything downstream without touching application logic.
- **Deletions** remove code that other files may depend on. Missing files cause build failures, broken imports, and runtime errors.
- **Renames** can break import paths, configuration references, and build system assumptions, especially in languages without automatic refactoring.
- **Source files** are the most common regression source but are lower priority than structural changes because their impact is usually more localized.
- **Test files** are rarely the cause of a production regression, but changes to test infrastructure can affect CI outcomes.

## Determinism

The ranking algorithm is deterministic: identical inputs always produce identical output. Ties are broken by ascending lexicographic path order. This means results are reproducible across runs and machines.

## Surface kind classification

Each file is classified by its path alone, using the `surface_kind()` function in `faultline-surface`. The first matching row applies:

| Kind | Rule |
|------|------|
| `lockfile` | Named `Cargo.lock`, `package-lock.json`, `yarn.lock`, `pnpm-lock.yaml`, `Gemfile.lock`, `poetry.lock`, or `composer.lock` |
| `workflows` | Under `.github/workflows/` |
| `build-script` | Named `build.rs` |
| `tests` | Under a `tests/` directory at any level |
| `benchmarks` | Under a `benches/` directory at any level |
| `scripts` | Under the top-level `scripts/` directory, or ending in `.sh` |
| `source` | Under a `src/` directory at any level |
| `docs` | Under the top-level `docs/` directory, or ending in `.md` |
| `migrations` | Path contains `migration` |
| `other` | Everything else, including `Makefile`, `CMakeLists.txt`, `.ps1` files, and source files outside a `src/` directory |

The `is_execution_surface` flag is checked separately. It is `true` for files under `.github/workflows/`, files named `build.rs`, files under the top-level `scripts/` directory, and files ending in `.sh`. A shell script under `tests/` therefore has the kind `tests` and is also an execution surface.

## Owner hints

Each suspect entry includes an optional `owner_hint` — a suggested person or team to contact about the file. Owner hints are derived from two sources, in priority order:

1. **CODEOWNERS file** — If `.github/CODEOWNERS` or, failing that, a root `CODEOWNERS` file exists in the repository's working tree, faultline parses it and matches each changed path against the patterns. The last matching rule wins, as on GitHub; if that rule lists several owners, the first one is shown. A path that no rule matches has no hint.

2. **Author frequency** — If no CODEOWNERS file exists, faultline uses `git log`: for each changed file, it finds the most frequent commit author in the last 90 days. Ties are broken by name.

If neither source produces an owner, the `owner_hint` is `null`.

## Where the data lives

The suspect surface is stored in the `AnalysisReport` as a `suspect_surface` array. Each entry is a `SuspectEntry` with fields: `path`, `priority_score`, `surface_kind`, `change_status`, `is_execution_surface`, and `owner_hint`.

The HTML report renders the suspect surface as a prioritized list with visual distinction for execution surfaces. The Markdown dossier includes the top 10 entries and says when others are left out. The JSON artifact includes the full array.

## Relationship to SurfaceSummary

The existing `SurfaceSummary` provides coarse bucketing (counts of source, test, doc, etc. files). The suspect surface is a complementary, finer-grained view that ranks individual files by investigation priority. Both are included in the report.
