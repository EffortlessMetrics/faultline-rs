# faultline-store

Filesystem-backed run store adapter for run metadata, observations, and reports.

Primary files:
- `src/lib.rs`

Responsibilities:
- Preserve atomic write semantics via `.tmp` + rename.
- Hold the operating system lock on `{root}/{run_id}.lock` from `prepare_run` to `save_report`. Never delete that file; `{run_dir}/.lock` only records the owner's PID for messages.
- Keep the store's `.gitignore`, because stored evidence is unredacted.
- Keep observation deduplication and deterministic sorting by `sequence_index`.
- Keep full probe log persistence in `save_probe_logs`.

Validation:
- `cargo test -p faultline-store`
- If mutating lock/path behavior, run tests that touch stale lock cleanup and resume paths.

