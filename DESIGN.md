# buildq v0.1 design

**Decision**  •  One Rust executable for Linux and macOS. Each submission waits in
the foreground, runs in its original directory and streams the child's output.
A short-lived supervisor holds the running ticket. The filesystem is the queue.
There is no service to install, socket to discover or background scheduler to
restart. After a reboot, pending commands are never replayed.

Claude Code, Codex and Antigravity can share a single workstation by wrapping
their existing commands. If two agents submit link-heavy builds, the second
waits. A third agent can run a small check in parallel in the fast lane.
This works across shells and repositories that see the **same state directory,
UID and local filesystem**. A private sandbox queue cannot coordinate with a
different mount. Independent lanes and hosts can still compete for resources.

```sh
buildq -- cargo test --workspace
buildq --fast -- cargo check -p parser
buildq status --local --all --json
buildq wait .
buildq --remote gpu-host -- cargo test --lib
```

The compatibility reference is the 893-line Python CLI. Preserve its local
protocol in both directions during rollout. Named lanes, structured queries,
log browsing and profile-driven offloading ship together in v0.1. All
machine-specific remote policy moves into user configuration.

## Why this interface

[Pueue](https://github.com/Nukesor/pueue) has a daemon, task groups, status
tables, JSON, log retrieval and wait/follow commands. Its [release history](https://github.com/Nukesor/pueue/blob/main/CHANGELOG.md)
documents client failure exits. [Task Spooler](https://manpages.debian.org/unstable/task-spooler/tsp.1.en.html)
uses a queue server, lists IDs and results, and usually spools output. Its
`-f` operation waits and returns the command's status. That foreground behavior
is the default here. A shell can use `buildq command && next` unchanged.
Copy the useful ID, elapsed time and machine-readable views. Keep output on
the caller's streams and store only completion metadata. Following the
[CLI Guidelines](https://clig.dev/), diagnostics go to stderr and structured
stdout contains exactly one JSON document plus a newline.

## Implementation boundary

One binary crate, Rust 2024, MSRV **1.89.0** for stable file locking. No
async runtime or worker pool. A synchronous poll loop handles signal wakeups,
child exits, SSH pipes and deadlines. Parse fixed wrapper options over
`args_os()` and pass opaque Unix arguments through. Skip config, Git, network
and history scans on the local execution path.

| File | Owns |
| --- | --- |
| `src/main.rs` | Parse, dispatch public and internal modes, return `ExitCode` after cleanup. |
| `src/cli.rs` | `Action`, selectors, lane validation, help, status text and JSON views. |
| `src/config.rs` | Immutable environment snapshot, account paths, TOML overlay and validated profiles. |
| `src/queue.rs` | `LanePaths`, `QueueGuard`, `Ticket`, ordered scans, enqueue, wait, cancel and read-only snapshots. |
| `src/supervise.rs` | Signal loop, supervisor handoff, sessions, priority, process identity, child wait and cancellation. |
| `src/disk.rs` | Target filesystem, decimal thresholds, remote usage and memory probes. |
| `src/remote.rs` | Worktree plan, SSH/rsync transport, remote entry, preparation and status probes. |
| `src/cargo_guard.rs` | Direct filter check, shell-word hints, deny rules and Cargo preparation decisions. |
| `src/logs.rs` | `EndRecord`, atomic persistence, history query and elapsed-time formatting. |
| `src/error.rs` | Contextual errors, outcome classification, child and wrapper exit mapping. |

The queue yields an owned ticket to the supervisor. Both local and remote
execution use this path. Only the remote path supplies a preparation step.
Read-only handles expose no creation or cleanup methods. Keep unsafe code in
small OS wrappers with documented descriptor, signal and buffer invariants.

### Reproducible dependency set

```toml
[package]
name = "buildq"
version = "0.1.0"
edition = "2024"
rust-version = "1.89"
license = "MIT OR Apache-2.0"

[dependencies]
getrandom = "=0.4.4"
libc = "=0.2.191"
serde = { version = "=1.0.230", features = ["derive"] }
serde_json = "=1.0.157"
shlex = "=2.0.1"
signal-hook = { version = "=0.3.18", default-features = false, features = ["iterator"] }
toml = { version = "=1.2.3", default-features = false, features = ["std", "parse", "serde"] }
```

Use `std` for files, locks, time, process launching and Unix streams. Use
`libc` for the remaining OS calls, `signal-hook` for pollable signal delivery
and `getrandom::fill` for collision-resistant filenames. Serde provides typed
records and profiles. TOML needs parsing only. Use `shlex` for shell-word
inspection and transport quoting, never to rebuild the local child's argv.
Use the standard test harness and subprocess fixtures, with no dev dependencies.

On 2026-12-25 a disposable manifest with these pins resolved, passed
`cargo check --offline --locked` and ran a dependency smoke test on Linux
with rustc and Cargo **1.100.1**. The probe used a copy of the registry.
All 30 registry archives in its lockfile matched checksums in
`~/.cargo/registry/cache`. Linux x86-64 and macOS arm64 resolved the same
23 active packages. macOS execution and the MSRV build remain release tests.
Commit `Cargo.lock` with the first implementation and verify this resolution
before accepting updates. Cargo omits build metadata in version requirements.

| Group | Additional exact packages in the lock |
| --- | --- |
| Active | `cfg-if 1.0.5`, `errno 0.3.15`, `signal-hook-registry 1.4.9`, `itoa 1.0.19`, `memchr 2.8.4`, `zmij 1.0.23` |
| Derive and Serde | `serde_core 1.0.230`, `serde_derive 1.0.230`, `proc-macro2 1.0.107`, `quote 1.0.47`, `syn 3.0.10`, `unicode-ident 1.0.27` |
| TOML | `toml 1.2.3+spec-1.1.0` resolves the direct pin, with `serde_spanned 1.1.3`, `toml_datetime 1.1.3+spec-1.1.0`, `toml_parser 1.1.7+spec-1.1.0`, `winnow 1.0.5` |
| Inactive on both targets | `equivalent 1.0.3`, `hashbrown 0.17.2`, `indexmap 2.14.2`, `toml_writer 1.2.0+spec-1.1.0`, `r-efi 7.2.0`, `windows-link 0.2.1`, `windows-sys 0.61.2` |

## Public contract

```text
buildq [--lane <name> | --fast | --check | --light] [--] COMMAND [ARG ...]
buildq --remote <profile> [--] COMMAND [ARG ...]
buildq status [--local] [--json] [--lane <name>] [--all]
buildq wait [<id|pid|directory>] [--lane <name>]
buildq cancel <id|pid> [--lane <name>]
buildq logs [--last N] [--json] [--lane <name>]
```

- Stop parsing at the first command word or standalone `--`. Remove just
  the wrapper separator. Preserve empty strings, whitespace, non-UTF-8 bytes,
  subsequent `--` and child flags. `buildq -- status` runs a program. Use
  this escape for reserved names and programs beginning with a dash.
- Accept lane options before a management verb or among its options.
  `--fast`, `--check` and `--light` all mean `--lane fast`. Print the fast
  lane notice on stderr. Reject conflicting selectors, `--all` with an
  explicit lane, a lane with `--remote`, unknown options, bad arity and
  missing commands with 2. A profile selects a separate remote main queue.
  `-h` and `--help` print relevant help to stdout and exit 0. Empty input
  or a bare separator prints usage on stderr and exits 2.
- Pass stdin, stdout, stderr, cwd, PATH, umask and environment through
  locally, adding the active ticket. No shell interpolation. To time the
  build alone use `buildq -- timeout 60 command`. An outer timeout includes
  queue time. Never treat closed diagnostic pipes as a reason to lose a log.

### Cargo mistakes to catch before any side effects

For a direct executable whose basename is `cargo`, skip `+`-prefixed words
for inspection. For `test`, `t` and `bench`, count positional filters up to
the first `--`. Ignore options, consuming one additional word only for these
exact standalone flags from the reference.

```text
-p --package --exclude -j --jobs --features -F --test --bin --example --bench
--target --target-dir --manifest-path --profile --message-format --color
--config -Z --lockfile-path -C
```

Attached and `--flag=value` forms consume no additional word. Reject
`cargo test a b` with 2, the count and quoted names, plus the correction
`cargo test -- a b`. Preserve `cargo +stable test -p lib one -- --exact`.
Do this before creating state, bypassing a nested wrapper or contacting a
host. This matches [Cargo's test grammar](https://doc.rust-lang.org/cargo/commands/cargo-test.html).
Apply shell-word inspection only to remote policy.

### Environment and path resolution

| Input | Meaning |
| --- | --- |
| `BUILDQ_STATE` | Nonempty primary base. Default to the real UID's passwd home via `getpwuid_r` plus `.local/state/buildq`, independent of a sandbox's rewritten `HOME`. |
| `BUILDQ_MIN_FREE_GB` | Main and custom lane floor, default 10. |
| `BUILDQ_FAST_MIN_FREE_GB` | Fast floor, default 2. |
| `BUILDQ_WARN_FREE_GB` | Warning level, default 40. |
| `CARGO_TARGET_DIR` | If nonempty check the filesystem holding it, otherwise check cwd. |
| `BUILDQ_ACTIVE_JOB` | Exact current ticket filename including `.job`, inherited by the child. |
| `BUILDQ_CONFIG`, `XDG_CONFIG_HOME` | Explicit TOML file and default user config root, respectively. |
| `BUILDQ_REMOTE` | Nonempty remote execution marker suppresses recursive probes and the short-job hint. It never selects a host. |
| `XDG_RUNTIME_DIR`, `TMPDIR` | Optional sandbox fallback roots, in that order. Empty means unset. |

Resolve relative paths once against the initial cwd. Keep the unsuffixed
primary path. Lane names match `[A-Za-z0-9][A-Za-z0-9_-]{0,63}`. Reserve
`main` for the base and map every other lane to a **sibling**, appending
`-<name>` to the basename. Thus `fast` uses `<state>-fast`. Avoid ambiguous
base names across independent queues and case-only differences on folding
filesystems.

For submit, wait and cancel, try the primary lane, then
`$XDG_RUNTIME_DIR/<lane-basename>` if set, then
`${TMPDIR:-/tmp}/buildq-<uid>/<lane-basename>`. For the default main lane
the latter two end in `buildq`. Create private directories (0700) and open
`queue.lock` for append/create (0600). Probe the actual open, skip duplicate
candidates and pin the selected directory for the whole operation. Warn on
stderr with both paths, isolation and the `BUILDQ_STATE` remedy. If all fail,
report the original error. A lock error or later write failure must never
split an established queue. Under shared temporary roots verify ownership
and private mode of the UID directory and lane. Refuse symlink substitution,
foreign owners and nonregular lock/ticket files using directory-relative
opens, no-follow flags and descriptor metadata.

### Exit contract

| Code | Meaning |
| --- | --- |
| 0 | Success, help, successful observation or completed wait, including no initial matches. |
| 1 | Unclassified wrapper/I/O failure, corrupt live queue on mutation, or cancel with no match. |
| 2 | Usage, invalid config or lane, disallowed remote command, bad worktree or Cargo filter mistake. |
| 69 | Remote helper incompatibility, unavailable Rust toolchain or required dependency. |
| 75 | Disk refusal, quota, unavailable remote resource measurements, unreachable host, transfer failure or lost transport. |
| 126 | Permission denied when executing or accessing required state. |
| 127 | Executable or required local command missing. |
| 128 + signal | Signal death or wrapper cancellation, e.g. 129 for HUP, 130 for INT, 143 for TERM. |

An executed command's normal exit byte passes through unchanged, even when
it coincides with a wrapper code. Use the diagnostic and end-record outcome
to distinguish refusal. A signalled child returns the signal mapping.
An explicit cancellation takes precedence over the child's trap exit or
subsequent KILL. This follows [shell conventions](https://www.gnu.org/software/bash/manual/html_node/Exit-Status.html)
and the [unavailable and temporary failure codes](https://man.freebsd.org/cgi/man.cgi?query=sysexits&sektion=3).
