# faultline-store

Filesystem-backed run store adapter for run metadata, observations, and reports.

Primary files:
- `src/lib.rs`

Responsibilities:
- Preserve atomic write semantics using a unique temporary file in the destination directory.
- Hold the operating system lock on `{root}/{run_id}.lock` from `prepare_run` to `save_report`. Never delete that file; `{run_dir}/.lock` only records the owner's PID for messages.
- Ignore fingerprint directories and their lock files without hiding unrelated files. Keep an existing `.gitignore` unchanged.
- Keep observation deduplication and deterministic sorting by `sequence_index`.
- Persist the captured previews in `save_probe_logs`. A truncated stream cannot be reconstructed from a preview.

Validation:
- `cargo test -p faultline-store`
- If mutating lock/path behavior, run tests that touch stale lock cleanup and resume paths.

