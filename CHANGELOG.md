# Changelog

## Unreleased

- Add `[local]` disk and Linux Btrfs metadata guards (`stop_disk_gb`, `max_disk_write_gb`, `min_btrfs_unallocated_gb`, `max_btrfs_meta_pct`; `exit 75`) and record `disk_delta_mb` in completion logs.
- Add opt-in Linux `bubblewrap` sandboxing (`--sandbox`, `--no-sandbox`, `--no-net`, `--sandbox-rw PATH`, and `[local]` `sandbox*` keys) with read-only `/`, masked credential dirs, and fail-closed validation.
- Prevent fast-lane starvation behind exclusive main queues (`fast_promote_seconds`), search all local lanes in `buildq wait`, step down repeated heat-pause thresholds, and accept `rsync 3.5.3` protocol 33 flags (`t`/`T`).
- Embed short Git commit hash and date in `buildq --version` when built from a checkout.
- Adopt descendants with Linux `PR_SET_CHILD_SUBREAPER` so `cancel` and `--max` terminate `setsid` and double-forked children, warning on any survivors.
- Add `[local]` launch gates (`min_mem_gb`, `max_temp_c`, `temp_sensor`, `exclusive_lanes`) and `--exclusive` cross-lane serialization, reporting `gated:*` state and `gated_seconds` in `status` and logs.
- Add `[local]` in-flight thermal and memory limits (`pause_temp_c`, `resume_temp_c`, `max_pause_seconds`, `stop_temp_c`, `stop_mem_gb`) plus `--no-pause`, recording `peak_temp_c`, `pause_count`, and `paused_seconds`.
- Add `--name LABEL` for readable job selection in `status`, `logs`, `wait`, and `cancel`, and `--max SECONDS` for per-job runtime limits (`exit 124`, `timed_out`).
- Pre-check disk headroom at submit time and scale default floors proportionally on small Linux `tmpfs` mounts.

## 0.1.0 · 2026-12-25

First standalone Rust release for Linux and macOS.

- Run foreground commands in a shared FIFO, with independent named lanes and a fast lane for small checks.
- Inspect queues without writing state. Wait for a snapshot, request cancellation by ticket, or read durable completion records as text or JSON.
- Keep a detached owner across submitter loss. Forward cancellation to the command group and enforce disk headroom before launch.
- Offload through named SSH profiles with preflight reservations, checksum transfers, isolated Cargo outputs and disconnect cancellation.
- Share canonical tickets with the Python CLI. Rust refuses to cancel legacy Python tickets without a verified process start time. Unknown leading flags and surplus selectors now return 2. A missing relative target directory now checks its nearest existing ancestor.

See [DESIGN.md](DESIGN.md) for the protocol and compatibility boundaries.
