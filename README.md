# buildq

Run one heavy build at a time across terminals, agents, and repositories. Wrap the commands Claude Code, Codex, OpenCode, and Antigravity already run. Two workspace builds line up in submission order while a small check can use a separate lane.

```sh
buildq -- cargo test --workspace
buildq --fast -- cargo check -p parser
buildq status --local --all
```

One Rust binary for Linux and macOS. Each caller waits in the foreground and receives the command's output and exit status. A local filesystem holds the queue. There is no daemon, and a reboot never replays work.

## Quickstart

Build with Rust 1.89 or later. The release command remaps home and checkout paths in compiler output. Try the binary without replacing an existing installation.

```sh
RUSTFLAGS="--remap-path-prefix=$HOME=home --remap-path-prefix=$PWD=." cargo build --release --locked
export PATH="$PWD/target/release:$PATH"
buildq --version
buildq -- sh -c 'echo "running in $PWD"'
buildq logs --last 1
```

Put the same wrapper in each agent's project instructions. Use the same UID and a shared local state directory. The default is `~/.local/state/buildq` under the account home. Set `BUILDQ_STATE` to choose a different base. An unwritable lane can fall back to a private runtime or temporary directory. The warning names both paths. Separate mounts and private sandbox queues cannot coordinate.

## Daily commands

| Command | Behavior |
| --- | --- |
| `buildq -- COMMAND ...` | Run in the main lane with the caller's cwd, streams and environment. |
| `buildq --fast -- COMMAND ...` | Use the fast lane. `--check`, `--light` and `--lane fast` share that queue. |
| `buildq --lane link -- COMMAND ...` | Create or join an independent lane beside the base directory. |
| `buildq --name "lint" -- COMMAND ...` | Label the job in `status`, `logs`, `--json`, `wait`, and `cancel`. |
| `buildq --max 60 -- COMMAND ...` | Enforce a runtime cap in seconds (`exit 124`, `timed_out`). |
| `buildq --exclusive -- COMMAND ...` | Serialize this job against all other local lanes. |
| `buildq --no-pause -- COMMAND ...` | Never pause for heat; stop at `pause_temp_c` instead (for benchmarks). |
| `buildq --sandbox -- COMMAND ...` | Isolate writes to `cwd` and a private `/tmp` via `bubblewrap` (Linux; masks `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.config/gh`, `~/.kube`, `~/.config/buildq`, `~/.netrc`). Add `--no-net` for offline runs, `--sandbox-rw PATH` for extra writable dirs, or `--no-sandbox` to opt out of `[local].sandbox`. |
| `buildq status --local --all --json` | Read primary queues without creating files or following fallbacks. Omit `--local` to probe configured hosts. |
| `buildq wait .` | Wait for matching jobs already queued in any local lane (main, fast, or named). Also accepts an ID, PID, or `--name`. |
| `buildq cancel 3 --lane link` | Request termination and return immediately. Accepts an ID, PID, or `--name`. |
| `buildq logs --last 10 --json` | Read the newest completion records in the selected lane. IDs can be reused. |

Use `--` before a reserved word or a program beginning with a dash. Everything after the first command word passes through unchanged. For multiple Cargo test filters use `buildq -- cargo test -- a b`. Put `timeout` inside the wrapper to exclude queue time.

**Keep secrets out of arguments.** Tickets and completion records include verbatim argv and paths. Logs contain metadata only and have no automatic retention limit. JSON reports use stdout. Diagnostics go to stderr.

### What happens under load

- Each lane admits its oldest live ticket. Locks survive submitter loss through a detached supervisor. A nested invocation carrying the exact running ticket bypasses its own queue.
- Jobs run at nice 10 or lower scheduling priority. INT, TERM and HUP reach the command group. On Linux, the supervisor enables `PR_SET_CHILD_SUBREAPER` so `cancel` and `--max` timeouts also signal and reap `setsid` and double-forked descendants; after five seconds remaining processes receive KILL, and any unkillable survivors are logged and reported on stderr.
- Use Rust `cancel` for Rust tickets. The Python reference omits `pid_start`, so Rust refuses to cancel those legacy tickets without verified process start times. Interrupt a legacy job in its original terminal. Python `cancel` can signal a reused PID.
- The main and named lanes require 10 decimal GB free by default. Fast requires 2 GB. Below 40 GB the wrapper warns. On small Linux `tmpfs` mounts, default floors scale proportionally (`25%` floor, `50%` warning) unless explicitly overridden. Disk headroom is checked at submit time as well as launch so jobs fail immediately instead of after waiting. Set `BUILDQ_MIN_FREE_GB`, `BUILDQ_FAST_MIN_FREE_GB` and `BUILDQ_WARN_FREE_GB` to tune these. A nonpositive local floor disables the check. A relative `CARGO_TARGET_DIR` is anchored at the original cwd and checked at its nearest existing ancestor.
- Optional `[local]` settings in `~/.config/buildq/config.toml` add machine-wide launch, in-flight resource, and sandbox guards without hardcoding hardware assumptions: `min_mem_gb` waits for available RAM before starting any lane, `max_temp_c` (Linux sysfs hwmon/thermal, optionally scoped with `temp_sensor`) waits to cool down, `exclusive_lanes` (e.g. `["main"]`) prevents other lanes from running concurrently with those lanes, and `pause_temp_c` / `resume_temp_c` / `max_pause_seconds` / `stop_temp_c` / `stop_mem_gb` pause (`SIGSTOP`/`SIGCONT`, excluded from `--max`) or stop (`exit 75`, `stopped-heat` / `stopped-memory`) running jobs that spike past safe limits. Use `--no-pause` on timing-sensitive benchmarks to stop instead of pausing. After repeated heat pauses the supervisor lowers the pause threshold and cools further before each resume so thermal mass cannot overshoot the stop limit at full width. `fast_promote_seconds` (default 60, 0 disables) makes a main-lane job yield to an aged waiting fast-lane job before taking the exclusive lock, so a steady main queue cannot starve short checks.
- In-flight disk and Linux Btrfs metadata guards prevent runaway builds from exhausting storage or Btrfs metadata chunks: `stop_disk_gb` hard-stops a running job (`exit 75`, `stopped-disk`) if target filesystem free space falls below the floor, `max_disk_write_gb` stops a job whose filesystem free-space drop exceeds the cap (recording `disk_delta_mb` in completion logs), and on Linux Btrfs mounts `min_btrfs_unallocated_gb` and `max_btrfs_meta_pct` read `/sys/fs/btrfs/<uuid>/allocation` unprivileged at both pre-flight (`refused-disk`) and in-flight (`stopped-disk`).
- Opt-in Linux sandboxing (`--sandbox`, `--no-net`, `--sandbox-rw PATH`, or `[local]` keys `sandbox`, `sandbox_net`, `sandbox_rw`, `sandbox_tmp_mb`) wraps jobs in `bubblewrap` (`bwrap --die-with-parent`) with read-only host `/`, read-write `cwd`, an isolated size-capped `/tmp` tmpfs, and masked credential directories. Refuses broad (`/` or `$HOME`) or credential-overlapping `--sandbox-rw` paths and fails closed if `bwrap` is unavailable.

Commands keep their exit byte. Wrapper failures use 1 for queue or I/O errors, 2 for usage or policy, 69 for unavailable remote tools, 75 for resource or transport failures, 124 for `--max` timeout, 126 for denied access, 127 for a missing executable and `128 + signal` for cancellation. Check the outcome in `logs` to distinguish a refusal from a command failure. Do not pipe `buildq` through `tail` and read the pipeline's status: the pipe hides buildq's exit byte (including 75); use `set -o pipefail` or `buildq logs --last 1`.

### Sharing dependencies between sequential builds

Two cold release builds of the same package in two directories normally compile every dependency twice. To share dependency artifacts between a baseline export and a branch build, run them **sequentially** with the same explicit `CARGO_TARGET_DIR` on the same filesystem, save or copy the baseline binary away, then rebuild the branch in that same target directory. Do not run two worktrees of one package concurrently against one target directory: Cargo hashes the library unit relative to the workspace, so worktrees can overwrite each other's `lib<pkg>-<hash>.rlib` and the freshness check can link the wrong code. Change a marker string or run `cargo clean -p <pkg>` when switching sources in a shared target if that risk is unwanted. A compiler cache such as `sccache` can also share compiled dependencies safely across directories.

## Offload a build

Save a profile in `~/.config/buildq/config.toml`. An absolute `XDG_CONFIG_HOME` changes the config root. `BUILDQ_CONFIG` selects an explicit file.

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

Use a trusted host with a pre-verified host key, noninteractive OpenSSH access and modern rsync on both ends. The SSH policy ignores SSH config files and accepts only separate `-p`, `-i` and `-l` pairs. Auto mode copies the current binary to a compatible host. Set `remote_bin = "path"` for a preinstalled compatible buildq.

**Review what leaves the machine.** The default sends the working tree including dirty, untracked and ignored files. Built-in exclusions cover Git metadata, common build trees and some credential files. Other secrets can travel. Use `sync_mode = "cwd"` for a smaller scope. A repository's `.buildq.toml` is ignored unless the private user file lists its canonical root in top-level `trusted_repos`. Repository settings cannot change destinations, add forwarded variables or remove user exclusions.

The host checks capacity before receiving sources. Each checksum transfer has a fresh generation with its own source, Cargo target and intermediate directories. All profiles using the same remote account and base share one remote FIFO. A remote build consumes no local slot. Remote stdin is reserved for disconnect detection. A lost result is uncertain and never retried automatically.

## Startup measurements

Warm wall time in milliseconds, reported as median / p95. Each row pools three interleaved runs of 100 measured samples per implementation, after five warmups per case.

| Invocation | Rust release | Python reference |
| --- | ---: | ---: |
| `--version` | 1.318 / 1.893 | unsupported |
| `--help` | 0.725 / 1.548 | 40.672 / 49.168 |
| `status --local` | 1.687 / 2.106 | 42.237 / 55.140 |
| `-- true` | 4.045 / 5.070 | 50.126 / 64.158 |

Linux x86-64, AMD Ryzen AI 9 HX 370, rustc 1.100.1, Python 3.14.10, private tmpfs queues, disk gates disabled and null stdio. The harness checks 106 successful completion records per implementation per run. Python treats `--version` as a program name, so `--help` provides the comparable startup case.

[Raw samples and load](benchmarks/linux-x86_64.json) · [Benchmark details](benchmarks/README.md) · [Protocol and acceptance plan](DESIGN.md)

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked --all-targets
cargo test --locked --test stress -- --ignored --test-threads=1
```

Loopback tests require Python 3 and rsync 3. They use disposable homes and a local SSH substitute. Set `BUILDQ_REFERENCE` to an absolute Python CLI path to exercise mixed queues. Append `--offline` to Cargo build or test options when the lockfile archives are cached.

## License

[MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE), at your choice.
