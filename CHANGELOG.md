# Changelog

## Unreleased

- Embed short Git commit hash and commit date in `buildq --version` when built from a checkout (with clean version-only fallback for crates.io / source tarballs).
- On Linux, adopt descendants with `PR_SET_CHILD_SUBREAPER` in the supervisor so `cancel` and `--max` timeouts also terminate `setsid` and double-forked descendants, and log/warn if any descendants still survive escalation.
- Add optional `[local]` machine-wide configuration gates in `config.toml` (`min_mem_gb`, `max_temp_c`, `temp_sensor`, `exclusive_lanes`) plus per-job `--exclusive` cross-lane serialization.
- Add `--name LABEL` to label jobs in `status`, `logs`, `--json`, `wait`, and `cancel`, and `--max SECONDS` to enforce a runtime cap (`exit 124`, `timed_out`).
- Pre-check local disk headroom before queueing so jobs fail immediately instead of after a long wait, and cap default floors proportionally on small Linux `tmpfs` mounts unless explicitly overridden.

## 0.1.0 · 2026-12-25

First standalone Rust release for Linux and macOS.

- Run foreground commands in a shared FIFO, with independent named lanes and a fast lane for small checks.
- Inspect queues without writing state. Wait for a snapshot, request cancellation by ticket, or read durable completion records as text or JSON.
- Keep a detached owner across submitter loss. Forward cancellation to the command group and enforce disk headroom before launch.
- Offload through named SSH profiles with preflight reservations, checksum transfers, isolated Cargo outputs and disconnect cancellation.
- Share canonical tickets with the Python CLI. Rust refuses to cancel legacy Python tickets without a verified process start time. Unknown leading flags and surplus selectors now return 2. A missing relative target directory now checks its nearest existing ancestor.

See [DESIGN.md](DESIGN.md) for the protocol and compatibility boundaries.
