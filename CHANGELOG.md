# Changelog

## Unreleased

- Add pre-flight and in-flight disk and Linux Btrfs metadata/unallocated guards in `[local]` (`stop_disk_gb`, `max_disk_write_gb`, `min_btrfs_unallocated_gb`, `max_btrfs_meta_pct`) reading `/sys/fs/btrfs/<uuid>/allocation` unprivileged (`exit 75`, `refused-disk` / `stopped-disk`), and record `disk_delta_mb` in completion logs.
- Add opt-in Linux `bubblewrap` sandboxing (`--sandbox`, `--no-sandbox`, `--no-net`, `--sandbox-rw PATH`, plus `[local]` `sandbox`, `sandbox_net`, `sandbox_rw`, `sandbox_tmp_mb`): mounts host `/` read-only, `cwd` read-write, an isolated size-capped `/tmp` tmpfs, masks credential directories (`~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.config/gh`, `~/.kube`, `~/.config/buildq`, `~/.netrc`), and fails closed if `bwrap` is missing or a broad/sensitive RW path is requested.
- Fix fast-lane starvation behind steady exclusive main queues (`fast_promote_seconds`), extend `buildq wait` across all local lanes, step down repeated heat-pause thresholds against thermal overshoot, and accept `rsync 3.5.3` (protocol 33) receiver feature flags (`t`/`T`).
- Embed short Git commit hash and commit date in `buildq --version` when built from a checkout (with clean version-only fallback for crates.io / source tarballs).
- On Linux, adopt descendants with `PR_SET_CHILD_SUBREAPER` in the supervisor so `cancel` and `--max` timeouts also terminate `setsid` and double-forked descendants, and log/warn if any descendants still survive escalation.
- Add optional `[local]` machine-wide configuration gates in `config.toml` (`min_mem_gb`, `max_temp_c`, `temp_sensor`, `exclusive_lanes`) plus per-job `--exclusive` cross-lane serialization. Jobs waiting on a local gate appear as `gated:lane` / `gated:memory` / `gated:heat` in `status` (with `"state": "gated"` and `"gate"` in `--json`) and record `gated_seconds` separately from `run` time once the command actually spawns. *(Upgrade note: jobs already queued by an older binary do not hold the cross-lane lock, so `--fast` and `main` can still overlap while a pre-upgrade queue drains.)*
- Add optional in-flight thermal and memory protection in `[local]` (`pause_temp_c`, `resume_temp_c`, `max_pause_seconds`, `stop_temp_c`, `stop_mem_gb`) plus `--no-pause` for timing-sensitive benchmarks: jobs reaching `pause_temp_c` are suspended across the entire process tree with `SIGSTOP` (`paused:heat` in `status`, excluded from `--max` runtime), resumed via `SIGCONT` once cool or after `max_pause_seconds`, and stopped cleanly (`exit 75`, `stopped-heat` / `stopped-memory`) if hard limits are exceeded (or at `pause_temp_c` under `--no-pause`). Completion logs record `peak_temp_c`, `pause_count`, and `paused_seconds`.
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
