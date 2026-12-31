# buildq

**buildq serializes builds across terminals and repositories using filesystem locks.** One Rust binary streams command output, preserves exit status, and coordinates resource limits without a daemon.

Run heavy workspace builds in FIFO order from one terminal while another checks status or runs a quick check on a separate lane:

```sh
# Terminal 1: serialize heavy builds in the main lane
buildq -- cargo test --workspace

# Terminal 2: quick check on the fast lane, or inspect the queue
buildq --fast -- cargo check -p parser
buildq status --local --all
```

By default, `--fast` runs in parallel with `main` so quick checks do not wait behind a long workspace build. Set `exclusive_lanes = ["main"]` under `[local]` in `~/.config/buildq/config.toml` (or pass `--exclusive`) if fast-lane jobs should wait for gaps between heavy builds.

Each caller waits in the foreground on Linux or macOS and receives live output and the command's exit status. Because the local filesystem holds the queue via `flock`, there is no background service to manage and a reboot never replays stale work.

## Installation and quickstart

Requires Rust 1.89 or later:

```sh
cargo install --git https://github.com/matchcase/buildq --locked
```

Or build from a local checkout:

```sh
cargo build --release --locked
export PATH="$PWD/target/release:$PATH"
```

Verify the install and inspect a completed job:

```sh
buildq --version
buildq -- sh -c 'echo "running in $PWD"'
buildq logs --last 1
```

Processes running under the same UID and local state directory share one queue (default: `~/.local/state/buildq`, override with `BUILDQ_STATE`). If the primary lane is unwritable, `buildq` falls back to a private runtime or temporary directory and warns on stderr with both paths. Separate mounts and private sandbox directories cannot coordinate.

## Daily commands

| Command | Behavior |
| --- | --- |
| `buildq -- COMMAND ...` | Run in the main lane with the caller's cwd, stdio streams, and environment. |
| `buildq --fast -- COMMAND ...` | Use the fast lane (`--check`, `--light`, and `--lane fast` share it; overlaps with `main` unless `exclusive_lanes` is configured). |
| `buildq --lane link -- COMMAND ...` | Create or join an independent named lane beside the base directory. |
| `buildq --name "lint" -- COMMAND ...` | Label the job in `status`, `logs`, `--json`, `wait`, and `cancel`. |
| `buildq --max 60 -- COMMAND ...` | Enforce a runtime cap in seconds (`exit 124`, `timed_out`). |
| `buildq --exclusive -- COMMAND ...` | Serialize this job against all other local lanes. |
| `buildq --no-pause -- COMMAND ...` | Stop at `pause_temp_c` instead of pausing for heat (for timing-sensitive benchmarks). |
| `buildq --sandbox -- COMMAND ...` | Run in a `bubblewrap` sandbox on Linux (`--no-net`, `--sandbox-rw PATH`, `--no-sandbox`). See [Opt-in Linux sandboxing](#opt-in-linux-sandboxing). |
| `buildq status --local --all --json` | Read primary queues without creating files or following fallbacks. Omit `--local` to probe configured remotes. |
| `buildq wait lint` | Wait for matching jobs already queued in any local lane (accepts a directory, ID, PID, or job label positionally; defaults to `.`). |
| `buildq cancel lint --lane link` | Request termination and return immediately (accepts an ID, PID, or job label positionally). |
| `buildq logs --last 10 --json` | Read the newest completion records in the selected lane. |

Use `--` before a reserved word or an executable beginning with `-`. Everything after the first command word passes through unchanged. For multiple Cargo test filters use `buildq -- cargo test -- a b`. Put `timeout` inside `buildq` (or use `--max`) to exclude queue wait time.

**Keep secrets off the command line.** Tickets and completion logs record verbatim argv and paths. Logs contain metadata only and have no automatic retention limit. JSON reports write to stdout; diagnostics write to stderr.

## Behavior under load

### Queueing, supervision, and disk floors

- **Strict FIFO per lane.** Each lane admits its oldest live ticket. Locks survive submitter loss through a detached supervisor. A nested invocation carrying the exact active ticket bypasses its own queue.
- **Process-tree cleanup.** Jobs run at nice 10 or lower scheduling priority, and INT, TERM, and HUP reach the command's process group. On Linux, the supervisor enables `PR_SET_CHILD_SUBREAPER` so `cancel` and `--max` also signal and reap `setsid` and double-forked descendants; after five seconds remaining processes receive KILL, and any unkillable survivors are logged and reported on stderr.
- **PID-reuse safety.** Rust tickets carry verified process start times (`pid_start`) and cancel via ticket-scoped requests. Legacy tickets lacking `pid_start` are not cancelled by raw PID; interrupt them in their original terminal.
- **Pre-flight disk headroom.** Main and named lanes require 10 decimal GB free by default, fast requires 2 GB, and below 40 GB triggers a warning. On small Linux `tmpfs` mounts, default floors scale proportionally (`25%` floor, `50%` warning) unless explicitly overridden. Headroom is checked at submit time as well as launch so low-disk jobs fail immediately. Tune via `BUILDQ_MIN_FREE_GB`, `BUILDQ_FAST_MIN_FREE_GB`, and `BUILDQ_WARN_FREE_GB` (a nonpositive local floor disables the check). A relative `CARGO_TARGET_DIR` is anchored at the original cwd and checked at its nearest existing ancestor.

### Optional `[local]` thermal, memory, and Btrfs guards

Optional `[local]` keys in `~/.config/buildq/config.toml` add machine-wide launch and in-flight guards without hardcoding hardware assumptions:

- **Launch gates:** `min_mem_gb` waits for available RAM before starting any lane; `max_temp_c` (Linux sysfs hwmon/thermal, optionally scoped with `temp_sensor`) waits to cool down; `exclusive_lanes` (e.g. `["main"]`) prevents other lanes from running concurrently with those lanes; `fast_promote_seconds` (default 60, 0 disables) lets an aged fast-lane job run before the next exclusive main-lane job so steady main queues cannot starve short checks.
- **In-flight thermal and memory limits:** `pause_temp_c`, `resume_temp_c`, `max_pause_seconds`, `stop_temp_c`, and `stop_mem_gb` pause (`SIGSTOP`/`SIGCONT`, excluded from `--max`) or stop (`exit 75`, `stopped-heat` / `stopped-memory`) jobs that cross safe limits. After repeated heat pauses the supervisor steps down the pause threshold and cools further before resuming to curb thermal overshoot. Pass `--no-pause` on timing-sensitive benchmarks to stop instead of pausing.
- **In-flight disk and Btrfs metadata guards:** `stop_disk_gb` hard-stops a running job (`exit 75`, `stopped-disk`) if free space drops below the floor; `max_disk_write_gb` stops a job whose filesystem free-space drop exceeds the cap (recording `disk_delta_mb` in completion logs). On Linux Btrfs mounts, `min_btrfs_unallocated_gb` and `max_btrfs_meta_pct` read `/sys/fs/btrfs/<uuid>/allocation` unprivileged at both pre-flight (`refused-disk`) and in-flight (`stopped-disk`).

### Opt-in Linux sandboxing

Pass `--sandbox` (or enable `[local]` keys `sandbox`, `sandbox_net`, `sandbox_rw`, `sandbox_tmp_mb`) to wrap jobs in `bubblewrap` (`bwrap --die-with-parent`) with read-only host `/`, read-write `cwd`, an isolated size-capped `/tmp` tmpfs, and masked credential directories. Add `--no-net` for offline runs, `--sandbox-rw PATH` for extra writable directories, or `--no-sandbox` to opt out of a config default. Broad (`/` or `$HOME`) or credential-overlapping `--sandbox-rw` paths are rejected, and missing `bwrap` fails closed.

### Exit codes

Executed commands keep their exit byte. Wrapper failures use `1` (queue or I/O error), `2` (usage or policy), `69` (unavailable remote tools), `75` (resource or transport failure), `124` (`--max` timeout), `126` (denied access), `127` (missing executable), and `128 + signal` (cancellation). Check `buildq logs` to distinguish a wrapper refusal from a command exit code. Avoid piping `buildq` into `tail` without `set -o pipefail`, as the pipeline hides `buildq`'s exit status.

### Sharing dependencies between sequential builds

Two cold release builds of the same package in two directories compile dependencies twice by default. To share dependency artifacts between a baseline checkout and a branch build, run them **sequentially** with the same explicit `CARGO_TARGET_DIR` on the same filesystem, copy the baseline binary away, then rebuild the branch in that target directory. Do not run two worktrees of one package concurrently against one target directory: Cargo hashes library units relative to the workspace, so concurrent worktrees can overwrite `lib<pkg>-<hash>.rlib` and link stale code. Run `cargo clean -p <pkg>` when switching sources if that risk is unacceptable, or use a compiler cache such as `sccache`.

## Offload a build

Save remote profiles in `~/.config/buildq/config.toml` (respecting an absolute `XDG_CONFIG_HOME`, or override via `BUILDQ_CONFIG`):

```toml
[remotes.builder]
host = "buildbox.example.com"
remote_base = "buildq-remote"
remote_bin = "auto"
ssh_args = ["-p", "22"]
sync_mode = "git-worktree"
sync_excludes = ["dist/", "artifacts/"]
forward_env = ["RUSTFLAGS", "RUST_BACKTRACE", "CARGO_TERM_COLOR"]
min_free_gb = 30
max_base_gb = 150
min_mem_gb = 8
nice = 19
jobs = 12
cargo_target_dir = "target"
cargo_fetch = true
deny_subcommands = ["run"]
```

```sh
buildq --remote builder -- cargo test --lib
buildq status --json
```

Use a trusted host with a pre-verified host key, noninteractive OpenSSH access, and modern `rsync` on both ends. The SSH policy ignores user/system SSH config files (`-F none`) and accepts only separate `-p`, `-i`, and `-l` pairs. `remote_bin = "auto"` copies the current binary to a compatible host; set `remote_bin = "path"` to use a preinstalled compatible `buildq`.

**Review what leaves the machine.** The default `sync_mode = "git-worktree"` transfers the working tree including dirty, untracked, and ignored files. Built-in exclusions skip Git metadata, common build trees, and standard credential patterns, though other untracked secrets can still travel; use `sync_mode = "cwd"` for a narrower scope. A repository's `.buildq.toml` is ignored unless its canonical root is listed in top-level `trusted_repos` in your user config, and repository overlays cannot change destinations, add forwarded variables, or remove user exclusions.

The remote checks disk and memory capacity before receiving sources. Each checksum transfer creates an isolated generation with its own source, Cargo target, and intermediate directories. Profiles sharing one remote account and `remote_base` share one remote FIFO without consuming a local slot. Remote stdin is reserved for disconnect detection; a lost result is reported as uncertain (`exit 75`) and never retried automatically.

## Using with coding agents

When multiple terminal sessions or coding agents (such as Claude Code, Codex, or OpenCode) run builds on the same workstation, instruct each tool to prefix heavy commands with `buildq --` and quick single-crate checks with `buildq --fast --`. Because every invocation shares the same `flock` queue under `~/.local/state/buildq`, concurrent agent sessions serialize automatically without a coordinator daemon.

## Startup measurements

Warm wall time in milliseconds, reported as median / p95. Recorded at `v0.1.0` (`f1209b9`, 2026-12-25) across three interleaved runs of 100 measured samples after five warmups per case. The Python column is a historical comparison against an earlier single-file Python implementation of the same queue protocol (not shipped in this repository); re-run the Rust measurements standalone with `python3 -B benchmarks/startup.py --rust-only`.

| Invocation | Rust release (`v0.1.0`) | Historical Python reference |
| --- | ---: | ---: |
| `--version` | 1.318 / 1.893 | unsupported |
| `--help` | 0.725 / 1.548 | 40.672 / 49.168 |
| `status --local` | 1.687 / 2.106 | 42.237 / 55.140 |
| `-- true` | 4.045 / 5.070 | 50.126 / 64.158 |

Linux x86-64, AMD Ryzen AI 9 HX 370, rustc 1.100.1, Python 3.14.10, private tmpfs queues, disk gates disabled, and null stdio. The harness verifies 106 successful completion records per implementation per run.

[Raw samples and load](benchmarks/linux-x86_64.json) · [Benchmark details](benchmarks/README.md) · [Protocol and architecture](DESIGN.md) · [Changelog](CHANGELOG.md)

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked --all-targets
cargo test --locked --test stress -- --ignored --test-threads=1
```

To strip local checkout paths from release binaries:

```sh
RUSTFLAGS="--remap-path-prefix=$HOME=home --remap-path-prefix=$PWD=." cargo build --release --locked
```

Loopback remote tests require Python 3 and rsync 3; they run inside disposable home directories using a local SSH substitute. Set `BUILDQ_REFERENCE` to an absolute Python CLI path to exercise mixed-version queues. When lockfile crates are cached locally, pass `--offline` before any `--` test-runner separator (for example, `cargo test --locked --offline --test stress -- --ignored --test-threads=1`).

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your choice.
