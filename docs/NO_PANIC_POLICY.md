# No-panic policy

This repository targets:

> No **unreceipted** panic-family behavior in production or tests.

"Panic family" means any of:

```
unwrap
expect
panic!
todo!
unimplemented!
unreachable!
unsafe string slicing
unchecked indexing/slicing
get(...).unwrap()
unwrap inside Result-returning functions
```

Test assertion macros (`assert!`, `assert_eq!`) are **not** in scope today.
A future migration to fallible test helpers may bring `panic_in_result_fn`
forward; it is not an active workspace lint today.

## Two rails, one policy

Clippy raises panic-family findings at the source-shape level. `todo!`,
`unimplemented!`, and `dbg!` are denied; the other panic-family lints are
staged at `warn` and do not block. The semantic checker owns the **exception ledger**: location, family, selector,
owner, reason, classification, and expiry — none of which fit cleanly into
a `#[expect(...)]` attribute alone.

```
Clippy            -> immediate IDE / CI feedback
xtask check-no-panic-family -> blocking gate; reads policy/no-panic-allowlist.toml
```

They reinforce each other; they do not replace each other.

The checker is a line-based text scan of every `.rs` file, including tests
and fuzz targets. It detects `.unwrap()`, `.expect(...)`,
`.get(...).unwrap()`, and the `panic!`, `todo!`, `unimplemented!`, and
`unreachable!` macros. It does **not** detect indexing or string slicing.
Those are covered only by the Clippy lints `indexing_slicing` and
`string_slice`, which run at `warn`, so no gate fails on them.

## Allowlist file: `policy/no-panic-allowlist.toml`

The allowlist currently has no entries: every detected call site has been
converted to a fallible alternative. New findings should be fixed rather than
added here.

Schema (current `schema_version = "0.3"`):

```toml
schema_version = "0.3"

[[allow]]
id = "panic-0001"                      # stable id; never reuse
path = "crates/example/src/parser.rs"  # or `glob = "..."`
family = "unwrap"                       # one of the panic-family names
classification = "test_helper"          # see classifications below
owner = "parser"                        # who owns the burn-down
explanation = "Fixture setup; migrate to fallible builder."
expires = "2026-07-01"                  # required; expired entries fail check

[allow.selector]
kind = "method_call"                    # or "macro_call", "index_expr", etc.
container = "parses_boundary_fixture"   # function/test name
callee = "unwrap"                       # method or macro name
receiver_fingerprint = "std::fs::read_to_string(path)"  # advisory

[allow.last_seen]
line = 42                                # advisory only — not part of identity
column = 17
```

### Identity

```
identity = path (or glob) + family + selector
```

`last_seen.line` and `last_seen.column` are advisory hints for the human
reviewer. They drift as code changes. They are **never** the matching key.

### Classifications

| classification    | meaning                                                          |
| ----------------- | ---------------------------------------------------------------- |
| `test_helper`     | exception inside a test fn / fixture builder                     |
| `test_oracle`     | the assertion is the test contract                               |
| `fixture_setup`   | one-time fixture construction at test boot                       |
| `infallible`      | provably cannot panic given local invariants                     |
| `scaffold`        | placeholder for an unimplemented seam (`todo!`)                  |
| `baseline`        | initial baseline at policy adoption; must burn down              |

### Families

```
unwrap
expect
panic_macro
todo
unimplemented
unreachable
get_unwrap
```

`family = "any"` matches every family. It was meant only for the initial
baseline; do not use it for new entries.

## xtask commands

```
cargo xtask check-no-panic-family   # blocking; reads the allowlist
cargo xtask no-panic propose        # writes target/policy/no-panic-proposed-allowlist.toml
cargo xtask no-panic baseline       # writes target/policy/no-panic-baseline.toml
cargo xtask policy-report           # roll-up across rails
```

Rules:

- `check-no-panic-family` fails if it finds an unallowlisted finding or
  an expired entry. An entry that matches nothing is counted as unused in
  the output and in `target/policy/no-panic.md`, but does not fail the check.
- `no-panic propose` and `no-panic baseline` never mutate `policy/no-panic-allowlist.toml`.
  Humans copy entries across by hand after review.

## Source-level suppressions

When a single call site needs an `#[expect(...)]`, reference the policy
id in the reason:

```rust
#[expect(
    clippy::unwrap_used,
    reason = "policy:no-panic:panic-0007 — see policy/no-panic-allowlist.toml"
)]
let parsed = candidate.parse::<u64>().unwrap();
```

This makes drift visible: a grep for `policy:no-panic:` lines up with
allowlist ids.
