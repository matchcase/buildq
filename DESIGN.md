# buildq v0.1 design

This independent project is available under [MIT](LICENSE-MIT) or
[Apache-2.0](LICENSE-APACHE), at the user's choice. Both license files
carry the copyright notice.

One Rust executable runs on Linux and macOS. Each local submission waits in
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

The compatibility reference is the 893-line Python CLI. Both versions can
share canonical tickets. Use Rust for cancellation throughout the rollout.
Named lanes, structured queries, log browsing and profile-driven offloading
ship together in v0.1. All
machine-specific remote policy moves into user configuration.

| Implementation question | Decision |
| --- | --- |
| How does an agent join the queue? | [CLI, lanes and exits](#public-contract) and [migration differences](#migration-from-python) |
| Which process owns a job? | [Queue protocol](#queue-protocol) and [supervision](#supervision-refusal-and-completion) |
| How does a remote build keep its own inputs? | [Remote profiles](#remote-profiles) and [mirror isolation](#shipping-and-mirror-isolation) |
| How do we verify compatibility and speed? | [Acceptance plan](#acceptance-plan) and [benchmark](#startup-benchmark) |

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
serde_json = { version = "=1.0.157", features = ["arbitrary_precision"] }
shlex = "=2.0.1"
signal-hook = { version = "=0.3.18", default-features = false, features = ["iterator"] }
toml = { version = "=1.2.3", default-features = false, features = ["std", "parse", "serde"] }
```

Use `std` for files, locks, time and Unix streams. Use
`libc` for the remaining OS calls, `signal-hook` for pollable signal delivery
and `getrandom::fill` for collision-resistant filenames. Serde provides typed
records and profiles. JSON arbitrary precision preserves all 20-digit ticket
sequences in status and history, including values above `u64::MAX`. TOML
needs parsing only. Use `shlex` for shell-word
inspection and POSIX remote shell quoting. Keep local argv opaque and
encode rsync's transport argument with its own grammar.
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

### Migration from Python

Two intentional behavior changes affect existing local callers.

1. **Parser.** Python can try an unknown leading option as a program, ignore
   surplus `wait` or `cancel` operands and treat `wait --help` as a selector.
   Rust rejects unknown leading options and surplus operands with 2 before
   touching state or signalling. `wait --help` prints help and exits 0.
   Use `buildq -- -program` for a dash-prefixed executable and pass one
   selector per invocation. Use `wait ./--help` for a directory of that name.
2. **Missing relative target.** With `CARGO_TARGET_DIR=missing/target` and
   neither component present, Python can walk to the empty string and skip
   the space check. Rust first anchors the path at the original cwd, then
   checks the nearest existing ancestor, including cwd itself. A low disk
   can therefore produce 75 where Python ran. No directory is created.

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

For submit, wait and cancel, try the primary lane followed by the runtime
and temporary roots. The default main lane uses this exact order.

1. `~/.local/state/buildq` or the explicit `BUILDQ_STATE`
2. `$XDG_RUNTIME_DIR/buildq` if the runtime root is set
3. `${TMPDIR:-/tmp}/buildq-<uid>/buildq`

Use the selected lane's actual basename in both fallback paths, including
custom state names and suffixes. Create private directories (0700) and open
`queue.lock` for append/create (0600). Probe the actual open, skip duplicate
candidates and pin the selected directory for the whole operation. Warn on
stderr with both paths, isolation and the `BUILDQ_STATE` remedy. If all fail,
report the original error. A lock error or later write failure must never
split an established queue. Under shared temporary roots require a private
lane and a user-owned UID parent with no group or other write permission.
The reference can leave a 0755 UID parent enclosing a 0700 lane. Accept that
layout unchanged. Refuse symlink substitution, foreign owners and nonregular
lock/ticket files using directory-relative opens, no-follow flags and
descriptor metadata.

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
| `128+sig` | Signal death or wrapper cancellation, e.g. 129 for HUP, 130 for INT, 143 for TERM. |

An executed command's normal exit byte passes through unchanged, even when
it coincides with a wrapper code. Use the diagnostic and end-record outcome
to distinguish refusal. A signalled child returns the signal mapping.
An explicit cancellation takes precedence over the child's trap exit or
subsequent KILL. This follows [shell conventions](https://man7.org/linux/man-pages/man1/bash.1.html#EXIT_STATUS)
and the [unavailable and temporary failure codes](https://man.freebsd.org/cgi/man.cgi?query=sysexits&sektion=3).

## Queue protocol

Use stable [`File::try_lock`](https://doc.rust-lang.org/std/fs/struct.File.html#method.try_lock)
for exclusive BSD `flock(LOCK_EX | LOCK_NB)` on local Unix filesystems.
POSIX `fcntl` record locks have different ownership semantics.
[Linux](https://man7.org/linux/man-pages/man2/flock.2.html) and
[Darwin](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/flock.2.html)
share a lock across duplicated or inherited descriptors. Close the last copy
to release it. Explicit unlock on any copy can release it prematurely.

**Interruptible acquisition.** Never use blocking `File::lock()` on a
cancellable path. The signal handlers use `SA_RESTART` and a blocked
[`flock` can restart](https://man7.org/linux/man-pages/man7/signal.7.html).
For every `queue.lock` acquisition, including status and handoff, and for
remote worktree, upload and capacity locks, check pending cancellation,
try once, and on `WouldBlock` poll signal and control FDs until the next
retry (at most 50 ms). Watch disconnects and deadlines throughout. On
EINTR return to event handling. Propagate other errors. Check cancellation
again immediately on success before mutating anything. Release partial
lock sets before waiting, retaining only owned lifetime resources such as
an existing ticket or lease. Never mask cancellation across a retry loop.
A stopped holder keeps ownership. A cancelled waiter can log and close its
own ticket without reacquiring the guard.

The std mapping and exclusive locking of read-only opens are platform
dependent. Require an interoperability test on every supported OS/toolchain.
A disposable Linux probe verified Python `fcntl.flock` against Rust in both
directions on read-only descriptors, including inheritance, last close and
owner SIGKILL. If a std implementation changes, pin the Unix adapter to
`libc::flock` with the same flags. [`rustix::fs::flock`](https://docs.rs/rustix/latest/rustix/fs/fn.flock.html)
also exposes the primitive but would add a dependency for an operation
already covered. Exclude network mounts with different lock semantics.

### Data on disk

```text
<state>/queue.lock
<state>/00000000000000000001-<rand>.job
<state>/logs/00000000000000000001-<rand>.json
```

The guard inode is permanent. Never replace it. The ticket's first line is
one compact JSON object with a terminating LF. The **only** additional line
is exactly `running\n`, appended once at admission. For example, a running
ticket can contain

```text
{"command":"cargo","argv":["cargo","check"],"directory":"<cwd>","queued":1800000000.25,"pid":4201}
running
```

Here and in history, timestamps are Unix seconds with fractional precision.
`command` is the program name on a ticket. `pid` identifies the submitter.
New writers add optional `pid_start` and `cancel_v1:true` fields on line one.
Accept unknown fields and old records with just `command` and `directory`.
Display a nonnumeric legacy ticket by its stem if no numeric ID is available.
Keep raw argv and cwd for execution. For arbitrary Unix bytes encode the
Python filesystem surrogate escapes on disk (`\udc80` through `\udcff`).
Isolate this codec at the JSON string boundary, using a byte visitor for
unpaired escapes. Public JSON supplies replacement text and optional raw byte
arrays for affected values. Terminal displays escape control bytes.

### Admission and recovery

**One validated live set.** Take the permanent lane guard exclusively by
the interruptible procedure above. Scan *every* `*.job`, including names
that fail validation. Open each ticket afresh and try its lock once. Never
probe an owner's duplicate. Success means abandoned, even if its PID exists.
A mutating scan may unlink the same verified inode under the guard. Read-only
scans close and skip it. `WouldBlock` means live. Unreadable files or other
lock errors make the scan incomplete and block admission.

Before enqueue, nested bypass, selection of the head and **again before
promotion** under the guard, enforce all of these conditions at runtime.

- Each live basename is `<20-digit-seq>-<rand>.job` with exactly 20 ASCII
  decimal digits, a positive sequence and a nonempty suffix. Accept existing
  Python random suffixes. Parse the entire prefix with checked arithmetic
  (u128), reject duplicate sequences and forbid wrap or a 21st digit.
  Sort by sequence. Fixed width and uniqueness make this identical to the
  reference's bytewise filename order.
- Every live record must parse and have either no second line or exactly
  `running\n`. At most one may be running, and **only the first live
  ticket may be running**. Reject a running non-head even if the head waits.
- A noncanonical live ticket, ambiguous order, bad record or invariant
  violation fails closed with 1 and identifies the offending name and lane.
  Never guess order from time, PID or a partial prefix. Do not enqueue,
  bypass, append a marker, launch, delete a locked ticket or fall back.
  An already queued submitter that must abort logs a prelaunch error and
  relinquishes only its own lock. Existing workers retain ownership.
  Unlocked debris is recoverable regardless of its spelling.

**Admission sequence.** FIFO follows publication under the guard, independent
of kernel wake order. Check positive PIDs with
[`kill(pid, 0)`](https://man7.org/linux/man-pages/man2/kill.2.html).
EPERM is inconclusive, ESRCH indicates disappearance. Compare start identity
where available. A dead or reused submitter PID never invalidates a held flock.

1. If the validated running head's exact filename matches
   `BUILDQ_ACTIVE_JOB`, release all guard and scan handles, restore signal
   state and use the [direct exec path](#executing-a-command). No second
   ticket, session, disk check or end record. A stale token queues normally.
2. Otherwise allocate one plus the largest live prefix, or **1** when empty.
   Generate 16 random bytes as lowercase hex, create the ticket exclusively,
   retry collisions, lock the new inode and flush line one before releasing
   the guard. Keep this open file description throughout ownership.
3. If behind, report the count ahead, head command (first 100 characters)
   and directory. Suggest `--light` for a local main wait. Rescan immediately
   and every 250 ms with sleep outside the guard, waking earlier on signals.
   Hand off only when this exact ticket is the waiting head.
4. The supervisor reacquires the guard and rebuilds the validated live set.
   Require the same head filename **and inode**, zero runners and no pending
   cancellation. Publish supervisor identity, append and flush the marker,
   and update mtime in that critical section. Record `started` before disk
   and preparation. Announce elapsed wait after releasing the guard.
5. Release the guard before output, preparation, execution or log I/O.
   Hold the ticket through recording the result, then close it. Subsequent
   mutating scans reap it as for a crash. Never expire a held ticket.

Scans cost O(n log n) for n entries with one probe descriptor at a time.
Idle queues have no polling process.

### Inspection and control

**Status.** Construct the primary lane path directly. Open only existing
directories, `queue.lock` and tickets read-only. Take the same exclusive guard
on the read-only descriptor, probe locks and copy data before formatting.
Never call state setup, try a fallback, write logs, create temporary files
or remove stale entries. `--all` checks main and fast, then valid named
siblings in lexical order that contain a queue guard. Report discovery
failures. Each lane is a separate snapshot. Never scan fallback roots.
`--local` skips config and all network work. Otherwise probe configured
remote queues once unless `BUILDQ_REMOTE` is set.

Read-only reporting tolerates invalid ordering. Show **all live tickets**,
including unpadded and nonnumeric names, in deterministic filename order.
Label the lane unsafe for admission, show the raw filename and reason,
and include per-ticket `ordering_error` and lane `admission_error` in JSON.
Use null for an unparseable numeric ID. Keep readable rows and counts
visible even when order is invalid. Never repair or promote from status.

```text
queue: <state> (main lane)
#1    running   1m08s  cargo check  in <cwd>  pid 4201
#2    waiting      4s  cargo test --lib  in <cwd>  pid 4202
1 running, 1 waiting
```

Use the reference widths (ID left 4, state 7, age right 7). Shell-quote
`argv` like Python's `shlex.join`, fall back to `command`, collapse whitespace
and truncate to 137 characters plus `...` only above 140. Omit absent PID.
Age from queued/started, falling back to ctime for waiting and mtime for
running. Clamp to zero and truncate seconds. Use `9s`, `2m03s` or `4h05m`.
Print `Build queue is empty.` for a readable empty queue. If missing or
unreadable, print the real path, lane and `not readable here` with the OS
reason. Do not imply observed emptiness. Retain exit 0 for a completed
status report including unavailable queues.

`--json` emits an object with `version: 1` and ordered `queues`. Each has
`profile` (null locally), `path`, `lane`, `readable`, nullable `error`,
`running`, `waiting` and `jobs`. Counts and jobs are null on inspection
failure. Each live job exposes `ticket`, `id`, `pid`, `submitter_alive`,
`command`, `argv`, `directory`, `queued`, `started`, `state` and `age_seconds`.
Use null for unknown fields and retain full commands.

**Wait.** Under the guard snapshot matching **filenames** once. No selector
means cwd. Digits match every ID or PID equal to that integer, including
collisions. Expand a leading tilde and resolve existing directories to
physical paths, otherwise compare the supplied string literally. Report
no match on stderr and return 0. Poll every 250 ms for that initial set.
Report remaining jobs on each membership or state change with ID, state,
100-character command and directory. Return 0 when all leave, regardless
of results. New jobs and reused IDs never extend the wait. Interrupting
this observer only ends observation.

**Cancel.** Match the same numeric union and retain the reference's directory
matching for legacy callers. Require a selector. Report each ID, PID, command
and directory on stderr. A match without a PID gets a warning. Return 0 on
delivery or a concurrent disappearance, 1 for no match. Return after
requesting termination without waiting for completion.

**Mixed-version boundary.** Legacy Python `buildq cancel` blindly sends
SIGTERM to the recorded submitter PID. Once the submitter dies a different
process may own that number while the supervisor still holds the ticket.
Mixed-version cancellation safety requires **Rust cancel**. Python
cancellation is outside this guarantee, including against new tickets.

- For Rust tickets keep the submitter PID for display and selection.
  Store the running supervisor's PID, OS process start time, ticket name,
  device and inode in a 0600 `<stem>.owner` sidecar, published atomically
  before the marker under the guard. Retain the two-line ticket format.
  Recheck the live inode, UID and owner identity, including supervisor PID
  and start time for a running ticket. Compare the submitter's start time
  for a waiting ticket. Handle the handoff window using the ticket identity
  even if the old submitter has exited.
- Deliver only a ticket-scoped `<stem>.cancel` request (0600, exclusive
  create, idempotent, bound to that ticket), never a raw PID signal for
  Rust tickets. If process data is unavailable or contradictory, warn and
  rely only on the verified live ticket and this request. The owner checks
  it at handoff, before spawn and at least every 250 ms while active, treating
  it once as SIGTERM. Reap orphaned sidecars under the guard after the ticket
  disappears. External signals to a live submitter still relay normally.
- A legacy owner cannot read the request. On Linux pin a candidate PID > 1
  with a pidfd, then verify UID, executable, [process start time](https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html),
  ticket inode and role. Require proof of the waiting submitter's open
  ticket or of the running supervisor holding that ticket and its relationship
  to the original submitter. Recheck identity and liveness under the guard
  before [`pidfd_send_signal`](https://man7.org/linux/man-pages/man2/pidfd_send_signal.2.html).
  Reject checks based only on PID existence or wall-clock age. If no
  race-safe target can be proven, including on platforms without a stable
  process handle, report the skipped legacy cancellation and return 1.
  Never guess a supervisor PID or fall back to a recycled number.

## Supervision, refusal and completion

```text
shell -> submitter (ticket PID, waits and relays)
             -> detached supervisor (new SID, owns ticket and final log)
                    -> command (new SID and PGID, nice >= 10)
                           -> workers in the command's group
```

### Executing a command

Use one explicit [`execve` candidate loop](https://github.com/python/cpython/blob/3.14/Modules/_posixsubprocess.c)
for normal, remote and nested execution. If argv[0] contains a slash, try
that path only. Otherwise split the effective PATH on colons, preserving
empty entries as cwd. For an unset PATH use the platform Python default
(`os.defpath`). Preserve argv[0], argv bytes and the effective environment.
Try execution directly without a separate access check. Never use libc
[`execvp`](https://man7.org/linux/man-pages/man3/exec.3.html) or a launcher
that can silently invoke `/bin/sh` on ENOEXEC.

Prepare candidate paths, argv and envp before fork. For supervised jobs use
a small async-signal-safe fork/exec shim with an errno pipe whose writer is
CLOEXEC. On failure write the selected errno and `_exit`, then let the
supervisor reap, diagnose and log. Nested bypass executes in place. On
exhaustion preserve the first error other than ENOENT or ENOTDIR, otherwise
the final errno, matching CPython. The wrapper maps EACCES/EPERM to 126,
ENOENT to 127 and other errors including ENOEXEC and final ENOTDIR to 1.
A later successful candidate wins. An executable text file without a
shebang never implicitly runs as shell input.

### Handoff and signal handling

Install SIGINT, SIGTERM and SIGHUP handling before enqueue. Use `signal-hook`'s
`SignalDelivery::with_pipe` over a Unix stream pair with `SignalOnly` and
poll its read end alongside SIGCHLD notifications, control pipes and
monotonic deadlines. Restore normal SIGCHLD reaping if initially ignored.
Treat [pending signals](https://docs.rs/signal-hook/0.3.18/signal_hook/iterator/struct.SignalsInfo.html#method.pending)
as an unordered, coalesced set. Drain before child-exit decisions and
after EINTR. Process each distinct cancellation in fixed priority order
**SIGINT > SIGTERM > SIGHUP**. Across all batches before finalization,
the highest priority observed determines `128+sig`. Forward each observed
kind while the group is active. Treat a cancellation marker or remote EOF
as SIGTERM. The first cancellation starts the grace period once.
No allocation, printing, filesystem mutation or waiting inside handlers.

- While waiting, a signal stops submission. Print signal number, elapsed
  wait and the first 120 characters of the quoted command, explicitly
  saying the command never ran. Persist `cancelled-waiting` and release.
- At the head, block the three cancellation signals across the handoff,
  drain previously delivered requests and launch the same executable in a
  private supervisor mode via the same fork/`execve` shim with an absolute
  executable path. Start a new session using
  [`setsid`](https://man7.org/linux/man-pages/man2/setsid.2.html) before exec.
  Pass the held ticket and any required control descriptors through this
  exec only, clearing CLOEXEC in the child. Validate the inherited descriptor
  against the ticket inode, reinstate CLOEXEC and read line one by offset
  (including original cwd, argv and queued time) before admission. Use a
  private pipe for extra remote settings, never command-line secrets.
- The submitter closes its duplicate **without unlocking**, switches to
  relaying to the supervisor PID, unmasks and waits for that specific child.
  The supervisor installs fresh handlers before unmasking and checks pending
  cancellation before starting work. Spawn failure leaves ownership and
  logging with the submitter. After successful handoff only the supervisor
  writes the result. A local parent disappearing after handoff does not
  terminate the supervisor. An explicit HUP still cancels. Inherited output
  pipes can break if their reader vanishes.
- After admission, call [`getpriority/setpriority`](https://man7.org/linux/man-pages/man2/getpriority.2.html)
  with `PRIO_PROCESS, 0` in the single-threaded supervisor so children inherit
  `max(current, 10, configured_nice)`. Clear errno first because -1 can be a
  valid priority. Fail before launching if the floor cannot be applied.
  Observe [Darwin priority rules](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/getpriority.2.html)
  and [session creation](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/setsid.2.html)
  on macOS.
- Launch the actual command in **another** session, making its PID the PGID.
  Keep all internal descriptors CLOEXEC, including the ticket and mirror
  lock. Explicitly close unneeded copies before exec. Only standard streams
  and caller-intended descriptors reach the job. Restore signal dispositions
  including SIGPIPE and unblock cancellation for the child. Limit child-side
  hooks to [async-signal-safe operations](https://man7.org/linux/man-pages/man7/signal-safety.7.html)
  such as close, fcntl, setsid and signal-mask restoration. Prepare argv,
  env and FDs in the parent. Never fork a threaded SSH reader.
- Block cancellation around spawn and PGID publication and check pending
  events immediately after. On INT, TERM or HUP send the same signal with
  [`killpg`](https://man7.org/linux/man-pages/man3/killpg.3.html) to the
  confirmed group (> 1). Forward further signals without extending the first
  **five-second** monotonic deadline. Continue escalation even if the leader exits
  while a grandchild ignores TERM. At the deadline send SIGKILL to remaining
  group members and reap the leader. Ignore ESRCH, surface permission errors.
- Observe exit via `waitid(P_PID, ..., WEXITED | WNOHANG | WNOWAIT)` before
  final `waitpid`. Keep the leader waitable during cancellation so a recycled
  group number is never targeted. See [Linux wait](https://man7.org/linux/man-pages/man2/waitpid.2.html)
  and [Darwin's implementation](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/kern_exit.c).
  Normally reap promptly and preserve the result. A deliberately backgrounded
  daemon cannot retain the ticket. Cancelled groups pay the grace period
  even if only a zombie leader remains.

This guarantee covers workers that stay in the PGID and a live supervisor.
A descendant changing session or group, uninterruptible kernel sleep, or
SIGKILL of the supervisor itself defeats portable cleanup. A killed owner
releases locks but cannot write a record. Linux
[`PR_SET_PDEATHSIG`](https://man7.org/linux/man-pages/man2/PR_SET_PDEATHSIG.2const.html)
tracks a parent thread, does not cover an entire tree and would conflict
with detached survival if used on the supervisor. Do not promise cgroup
containment on either platform.

### Disk gate

At the head, before preparation, walk from the resolved target up to the
nearest existing ancestor. With [`statvfs`](https://man7.org/linux/man-pages/man3/statvfs.3.html)
compute available bytes as `u128(f_bavail) * u128(f_frsize)`. Use blocks
available to an ordinary user. A GB is **1,000,000,000 bytes** throughout.
Parse finite decimal thresholds, compare before rounding and display free
space to one decimal. Invalid numbers are usage errors. A local minimum
of zero or less disables both refusal and warning. Preserve the reference's
fail-open behavior for a failed local disk probe.

- Below the lane minimum, refuse with 75 and name the path, available
  space, controlling variable and cleanup or fast-lane remedy.
- At or above the minimum but below the warning level, run and suggest
  `cargo-prune` on stderr. At the warning level print nothing.
- A remote positive floor is mandatory to verify. Recheck before exec
  after long preparation. Filesystem capacity can change after any probe.

### End records and logs

Write `<lane>/logs/<ticket-stem>.json` (strip `.job`). Use the ticket sequence
as numeric `id`, the **argument array** as `command`, and null for a missing
start time. Accept legacy null `queued` times. The example is one complete
record.

```json
{"id":1,"command":["cargo","check"],"directory":"<cwd>","queued":1800000000.25,"started":1800000002.5,"ended":1800000007.75,"exit":0,"outcome":"finished"}
```

| Outcome | Point of completion |
| --- | --- |
| `cancelled-waiting` | Signal or remote disconnect before admission, null start. |
| `aborted` | Admitted to the waiting list but a later queue invariant or handoff failed before the running marker. Exit 1, null start. |
| `refused-disk` | Head failed the disk gate, exit 75. |
| `refused-prepare` | Remote preparation failed or was cancelled before command launch. |
| `finished` | Execution result, launch error or cancellation during execution. |

Create `logs` privately. Write to an exclusive 0600 temporary file in that
directory, flush and `sync_all`, rename atomically, then
[sync the directory](https://man7.org/linux/man-pages/man2/fsync.2.html)
where supported. Sync the lane directory on first creation of `logs`.
Warn on persistence failure and preserve the actual result even on ENOSPC.
An interrupted temporary file is never visible as history. No automatic
retention policy or command-output capture. Warn in help that argv and paths
are stored verbatim and secrets should stay off the command line.

`logs` reads only regular `logs/*.json` in the primary selected lane.
Sort by descending `(ended, filename)`, independent of reusable IDs.
`--last N` takes the first N valid records, default all, zero none.
Use a bounded heap for finite N. Show ID, outcome, exit, wait/run duration,
command and directory. `--json` returns a JSON array of full records.
Missing history is empty. Warn and skip bad individual records, returning
1 for an incomplete view. No state setup, fallback, writes or SSH.

## Remote profiles

Choose one user file in order, honoring a nonempty `BUILDQ_CONFIG`, then
`$XDG_CONFIG_HOME/buildq/config.toml` when the root is absolute, then
`~/.config/buildq/config.toml`. An explicit missing file is an error.
An absent default means no profiles. Validate UTF-8 TOML with unknown
keys denied. Missing profiles or invalid configuration fail a remote
submission before SSH. A status config error becomes a diagnostic beside
the local results. Never let profile parsing block a local build.

```toml
[remotes.gpu-host]
host = "buildbox.example.com"
remote_base = "buildq-remote"
ssh_args = ["-p", "22"]
sync_mode = "git-worktree"
sync_excludes = ["dist/", "artifacts/"]
extra_paths = ["../shared-lib"]
forward_env = ["RUSTFLAGS", "RUSTDOCFLAGS", "RUST_BACKTRACE", "RUST_LOG", "RUST_TEST_THREADS", "CARGO_TERM_COLOR"]
min_free_gb = 30
max_base_gb = 150
min_mem_gb = 8
nice = 19
jobs = 12
deny_subcommands = ["run", "r"]
remote_bin = "auto"
cargo_target_dir = "target"
cargo_fetch = true
```

Profile names follow lane syntax. The example opts into a specific resource
budget and synchronization policy. Defaults are defined below.

| Fields | Defaults and validation |
| --- | --- |
| `host`, `remote_base` | Require a DNS name or SSH destination with optional login, no option prefixes, spaces or shell syntax. Base defaults to `buildq-remote`, a normalized relative path below the remote account home. |
| `ssh_args` | Empty argv array. Permit only the port, identity and login pairs specified in the [SSH policy](#one-ssh-policy). |
| `sync_mode` | `git-worktree` uses the entire working tree. `cwd` uses just the current directory. |
| `sync_excludes`, `extra_paths` | Empty arrays. Add exclusions to built-ins. Extra files/directories resolve relative to the source root and retain their sibling layout. |
| `forward_env` | Default to the six names in the example. Explicit lists replace defaults. Only present keys travel. Reject invalid names, loader injection variables and overrides of PATH, HOME, queue and transport controls. |
| `min_free_gb`, `max_base_gb`, `min_mem_gb` | Default 30, 150 and 8 decimal GB respectively. Finite nonnegative values, zero disables that gate. |
| `nice`, `jobs` | Default 19 and 12. Accept integers 10–19 and positive job counts. Set `CARGO_BUILD_JOBS`. [Explicit Cargo flags can override it](https://doc.rust-lang.org/cargo/reference/config.html#buildjobs). |
| `deny_subcommands` | Default empty. Normalize common Cargo aliases and check every detected invocation. |
| `remote_bin` | Default `auto` copies the current executable. `path` resolves a preinstalled `buildq` on the remote PATH. |
| `cargo_target_dir` | Default `target`, a relative subdirectory of each generation's private output root. Reject absolute paths, traversal and symlinks. |
| `cargo_fetch` | Default true enables a preparatory Cargo fetch for Cargo jobs. False skips it. |

**Repository trust.** A repository must never silently redirect a build,
upload a sibling or add an SSH option. Enable a root `.buildq.toml` override
only for canonical repository roots explicitly listed in `trusted_repos`
in the user file. Identify the nearest enclosing `.git` directory or
worktree file by walking parents, with cwd as the root outside Git. Ignore
untrusted overlays, reject symlinked config files and require a private
user-controlled trust file. Merge by profile name and then by field before
defaults. Arrays replace by default. Keep destinations, SSH, binary
selection, trusted roots, extra sources and environment disclosure under
user control. Permit repository overrides of Cargo settings and job budgets.
Combine repository exclusions and denials with the user's lists so a checkout
cannot remove a user's restrictions.

**Policy.** Inspect direct cargo basenames, toolchain overrides and
shell-word sequences including `sh -c 'cargo check && cargo run'` using
`shlex`. Denied subcommands or malformed inspected shell text return 2
before transfer. Revalidate structured fields remotely. This is a mistake
guard. Arbitrary programs, aliases and computed shell commands require
the same trust as running code directly on the destination.

### Source selection and mandatory exclusions

In `git-worktree` mode use `git rev-parse --show-toplevel` and verify the
physical cwd belongs to the canonical root. Preserve its relative components.
In `cwd` mode the source root is cwd and the component list is empty.
Include dirty, untracked and ignored files subject to the filters below.
Warn that other ignored secrets may travel. Resolve explicit extras below
the source or its immediate parent and preserve sibling layout. Reject
missing sources, overlaps, symlink traversal, reserved names, unsafe
basenames and escapes. Validate top-level sources **and their ancestors**
against the exclusions too, so an explicit source cannot bypass a filter
by starting inside a protected directory.

Use a single exclude-only compiler for every source and every profile.

1. Mandatory patterns at any depth are `.git`, `target/`, `node_modules/`,
   `__pycache__/`, `.env`, `.env.*`, `.ssh/`, `*.pem`, `*.key`, `id_rsa`
   and `id_ed25519`. Append user exclusions, then trusted repository
   exclusions. Ignore untrusted overlays entirely. No layer can delete,
   replace, reorder or precede the mandatory rules.
2. Validate decoded TOML strings as patterns **before any SSH or rsync**.
   Reject empty patterns, surrounding whitespace, control characters
   (including CR, LF and NUL), any `!`, leading `+`, `-`, `H`, `S`, `P`,
   `R` or `:`, and merge directives. Reject `.` as a rule token, dot
   merge forms with separators or modifiers, and long-form rule tokens
   such as `merge`, `dir-merge`, `clear`, `include` or `exclude`.
   Invalid input fails the whole request with 2. Never trim and reinterpret.
3. Emit exactly one argv element `--filter=- <pattern>` per rule, equivalent
   to shell notation `--filter='- <pattern>'`. The minus and space come
   from buildq. Never give input to raw `--exclude`, a filter file, an
   include rule or a merge option. In [rsync's rule language](https://download.samba.org/pub/rsync/rsync.1)
   a standalone `!` can clear earlier rules. No accepted overlay can emit a
   reset or positive rule. Adding a negative rule can only subtract files.

### One SSH policy

Generate one validated OpenSSH argv for **all** operations, including
observation, bootstrap, capacity checks, rsync, cleanup and execution.
Use [`-F none`](https://man.openbsd.org/ssh.1) to ignore system and user
`ssh_config`. v0.1 has no opt-in for custom SSH config. Require a directly
resolvable host and pre-provisioned host keys. Validate the destination
separately and normalize any login once. Profile `ssh_args` may supply only
separate option/value pairs `-p` (1–65535), `-i` (identity path) and
`-l` (login). Reject duplicates, conflicting logins, empty or control-bearing
values, alternate config, arbitrary `-o` options and extra destinations.
Disable environment overrides such as `RSYNC_RSH`, `RSYNC_PROTECT_ARGS`
and `RSYNC_OLD_ARGS` when constructing rsync's environment.

Apply [OpenSSH options](https://man.openbsd.org/ssh_config.5) explicitly
with `-T`, `BatchMode=yes`, `StrictHostKeyChecking=yes`, `UpdateHostKeys=no`,
`ControlMaster=no`, `ControlPath=none`, `ControlPersist=no`,
`ClearAllForwardings=yes`, `ForwardAgent=no`, `ForwardX11=no`,
`PermitLocalCommand=no`, `ServerAliveInterval=15` and
`ServerAliveCountMax=4`. Supply `ConnectTimeout` once, 8 seconds normally
or 3 for observation. Only deadline and stdin handling vary by operation.
Launch transport helpers in their own sessions without a local shell.

Keep the two quoting rules separate.

- OpenSSH passes remote command text through a shell. Use fixed launchers
  with validated, POSIX-quoted path components. Put arbitrary job data
  in the framed request. Apply the same rule to `--rsync-path`.
- [Rsync's `-e` parser](https://download.samba.org/pub/rsync/rsync.1)
  takes a **single** command string. Single-quote every word of the SSH
  vector, double each embedded single quote and join with one ASCII space.
  For instance `a b'c` becomes `'a b''c'`. Backslashes remain literal.
  Pass the result as the one argument following `-e`. Do not use a POSIX
  shell joiner here. Let rsync append its destination and server arguments.

### Shipping and mirror isolation

Let `B` be the remote account home joined with `remote_base`. All clients of
that account and base share `B/.queue`. Set `BUILDQ_REMOTE=1` and
`BUILDQ_STATE=B/.queue` in the executor and descendants. An unusable
remote queue returns 75 without fallback. Offloading never uses a local slot.

Use a safe worktree basename plus a stable 64-bit FNV-1a suffix over the
profile name, NUL and canonical local root for the key. Under `M/.lock`,
where `M = B/<key>`, compare the full identity against private metadata
and refuse collisions. Generate a fresh random 128-bit nonce per submission.
Reserve `G = M/generations/<nonce>` by exclusive creation after preflight.
Never reuse a generation.

```text
B/.queue/                         remote FIFO and logs
B/.capacity.lock                  serializes upload budget decisions
M/.lock                           excludes receiving and execution
G/lease                           per-generation ownership flock
G/owner.json                      identity, phase and ticket binding
G/input/<root-name>/              completed input tree, siblings alongside
G/out/<cargo_target_dir>/         initially empty final artifacts
G/build/                          initially empty Cargo intermediates
```

**Bootstrap.** In `auto` mode probe OS and architecture, create private
`B/.bin`, checksum-sync the executable to a unique temporary name and
check loader and protocol compatibility. Publish atomically, pin that
version through transfer and run and retain `B/.bin/buildq` for status.
In `path` mode probe the existing executable. Incompatibility returns
69 with the PATH-mode remedy. Observation never bootstraps anything.

**Reserve before sending sources.** Run `--remote-run reserve` over SSH.
Supply key, nonce, policy and a conservative upload estimate from the local
source walk, including extras, directory entries and allocation rounding.
Interpret anchored rules relative to the transfer root and directory rules
only for directories. Count entries whenever a pattern match is uncertain.
Send the byte estimate and entry count, including implied parents. Use
the destination filesystem's larger block or fragment size with a 4 KiB
minimum. Allow one block of rounding slack and two metadata blocks per
entry in addition to the rounded byte estimate.
Under the worktree and base capacity locks, reclaim eligible abandoned
uploads, then measure ordinary-user free space on the staging filesystem
and allocated usage across B. Include outstanding reservations exactly
once in projections. For each enabled gate refuse with 75 if projected free
space falls below `min_free_gb`, projected base use exceeds `max_base_gb`,
or measurement fails. No generation payload or receiver may start before
success. Store an expiring reservation with the projected bytes. Issue two
independent single-use tokens in the reservation response, one for receipt
and one for claiming the job after publication. Initialize the lease and
owner record in a private staging directory, then atomically rename it to
the nonce without replacing any existing entry. Release the locks before
replying.

If a transfer fails before dispatch, `--remote-run abandon` can release
a reserved or ready upload. Send the base, key, nonce and unused claim
token in a private frame. Verify the identity, both locks, free lease,
phase and absence of live groups before cleanup. A client must never
attempt this after dispatch. Reclaim unbound bootstrap files after an
hour, preserving the shared status executable, busy pins and names bound
to generations across all mirrors.

**Receive.** Run [rsync](https://download.samba.org/pub/rsync/rsync.1)
from the source parent using `./`-prefixed relative sources, the compiled
filters, `--checksum --archive --relative --safe-links --no-devices
--no-specials` and a terminating `--` before operands. Require a new, empty
`G/partial`. Forbid `--copy-dest`, link/compare bases, in-place updates,
timestamp-only reuse and shared hard links. No previous tree is a source
of data, even when size and mtime match.

The fixed `--rsync-path` invokes `--remote-run receive` with the validated
hexadecimal receipt token. Reject sender mode, out-of-tree writes and any
other destination. Acquire `M/.lock` and `B/.capacity.lock` interruptibly.
Take the generation lease without waiting, validate reservation, owner,
token, expiry and receiver argv, then consume the token. Recheck capacity
including this reservation once, then start the receiver.
Keep both locks and the lease through transfer and verification,
so concurrent uploads cannot both spend the same space. Report contention
on stderr. Preserve stdin/stdout for rsync's protocol. Record receiver
identity before allowing writes. Require successful receiver exit and rsync
transfer verification, then remeasure actual usage, retire the reservation
and rename `partial` to `input` within G. Publish `ready` atomically last.
The client submits only after local rsync also succeeds. Disconnect,
verification failure or excess usage aborts the transfer with 75.
Report source, destination and elapsed time. A source concurrently edited
during the copy still requires a new submission for a coherent revision.

**Execute by identity.** The run request claims the exact ready generation
once under its lease and consumes the claim token. Bind the generation
to the full ticket filename before releasing the queue guard. Carry the
lease across supervisor handoff like the ticket.
At the head reacquire `M/.lock` interruptibly outside the queue guard.
Verify the generation, phase and ticket binding before preparation.
Run directly in this generation. There is no shared `current` path or tree
swap. The synchronizer never modifies a published tree. Only its own job
can write there. Keep the worktree lock through preparation, execution,
bounded draining, reaping and logging. A new transfer waits for this lock.
Queue order can differ from transfer order without changing any job's inputs.
The trade-off is a full source transfer and a cold project build per request.

### Generation ownership and cleanup

Keep a private, atomically updated owner record outside transferred files.
It names the UID, worktree, nonce, phase, reservation bytes, last transition,
lease holder PID and start time, receiver identity, helper and job PGIDs
and bound ticket as each becomes available. Gate every generation child
before exec until its identity is durable. Clear it only after reaping
and confirming the process group is gone. Explicit pre-receiver and verified
phases distinguish safe recovery points from a receiving record with an
unknown receiver. A receiver or claimant holds the generation lease
continuously during its phase. Claim with a nonblocking exclusive lease and revalidate
metadata after acquisition. A second claim or expired token fails closed.
A live claimant retains its lease while waiting in the queue, even for days.

- On transfer failure stop and reap the receiver group before deleting
  partial data. On cancellation or completion persist the result, mark
  the generation terminal, then release ownership. Reclaim only that
  generation's inputs and outputs. Never delete queue logs or the mirror.
- Sweep the worktree on the next reservation and after completion, without
  a daemon. Also check other worktrees in B one at a time before a quota
  refusal, releasing this worktree's locks first and rechecking capacity
  afterwards. Expire unclaimed reservations and ready uploads after one hour.
  Interrupted receiving, claimed and running phases require positive evidence
  that their owners have gone. Age alone never authorizes removal.
- Under `M/.lock`, skip a busy generation lease immediately. For a free
  lease revalidate ownership, phase, nonce, receiver and supervisor
  PID/start times, any recorded child group and the exact ticket flock.
  Skip active, queued, recently ready, foreign, malformed or ambiguous
  entries. A crash during publication leaves an incomplete generation
  ineligible for execution. After proving
  abandonment, rename the owned directory to a private trash name, reconcile
  its reservation under the capacity lock and remove by descriptor-relative
  traversal without following symlinks. Retry interrupted cleanup later.
  Count retained bytes toward quota and report unreclaimable space.

Acquire the worktree lock before the base capacity lock. Never wait for
another generation's lease or hold the queue guard during unrelated lock
acquisition. A long-lived generation lease is an ownership token and stays
held across interruptible waits. Capacity checks govern admission. Concurrent
builds or unrelated writers can still consume free space.

### Internal run protocol and disconnects

The remote side is the same binary. `--remote-run` is an internal,
version-checked entrypoint. Probe, reserve, receive, abandon and run have distinct parsers.
Reject malformed requests before queueing. A run starts one non-PTY SSH
process with a **private stdin pipe**. The submitter owns its only write
end. All copies are CLOEXEC.

- Send one four-byte big-endian length followed by a bounded UTF-8 JSON
  request (maximum 16 MiB) with version, validated base/key/nonce, the
  generation claim token from the reservation, relative cwd components,
  argv, allowlisted environment and effective resource/Cargo settings.
  Unix byte strings use byte arrays. Reject NUL, bad lengths, unknown versions,
  invalid paths or keys and empty commands. Never send the whole environment.
  Keep the pipe open after the frame. The remote ticket records the intended
  generation cwd.
- Reserve SSH stdin for control in run mode. Watch EOF, HUP and read errors
  in the same poll loop while queued, acquiring locks, waiting for memory,
  preparing and executing. Transfer the read end to the detached supervisor
  at handoff. Give the actual remote command and prepare helpers null stdin.
  A dropped submitter also closes this pipe. Treat EOF as TERM, cancel
  waiting work or terminate the current process group, then release the
  mirror after persisting a single end record. No nested queue or SSH reader thread.
- Multiplex remote stdout, stderr, diagnostics and one final exit byte on
  SSH stdout as frames (kind byte, big-endian u32 length, payload up to
  64 KiB). Protocol v1 assigns kinds 1–4 respectively. Hand off the sole
  frame writer with the ticket. Keep SSH's own stderr separate. Drain both
  child streams with bounded buffers and nonblocking I/O while watching
  signals, deadlines and transport errors. Send at most one batch per
  inherited stream to its writer thread and poll the private acknowledgment
  pipe. Only the writer can block on the caller's stream. Never join a
  stalled writer or change caller file status flags. If a 512 KiB buffer
  stays full for 500 ms on the client, drop only that sink. Allow two
  seconds for a full shared SSH channel so the client can resume reading
  first. Keep draining the child pipes and discard undeliverable bytes
  even before the leader exits. Report truncated delivery with exit 75
  on the client and preserve the command's exit status in remote history.
- **Bound the output tail.** After leader exit and required process-group
  shutdown, reap the leader and drain remaining capture pipes for at most
  **500 ms** on a monotonic clock. Normal completion starts the timer on
  leader exit. Cancellation first completes the five-second group escalation.
  EOF ends draining early. Neither incoming bytes nor blocked downstream
  writes reset the timer. At expiry close both read ends even if an escaped
  descendant still holds a writer. Flag truncated output in the end record
  as `output_truncated: true` and warn when possible. Apply the same bound
  to captured prepare helpers. A failure to update reaped child metadata
  after draining emits a warning and preserves the completed exit status.
  End logging and lock release never wait on a pipe or SSH consumer.
- Make one bounded final flush (at most 500 ms) after recording the result
  and releasing locks. Preserve complete frame boundaries. On an unfinished
  frame or blocked transport close the connection without claiming success.
  Otherwise send the final result and exit the remote wrapper with 0.
  This preserves a genuine command exit 255 under
  [SSH's error convention](https://man.openbsd.org/ssh.1#EXIT_STATUS).
  Invalid, duplicate or missing results and transport failure return 75
  with an uncertain-outcome warning. Never replay automatically.
- Local INT, TERM or HUP closes the SSH writer first. Allow up to 10 s for
  remote cleanup before killing and reaping the local SSH group. Return
  128 plus the local signal even when the remote sees TERM. During upload,
  cancel and reap the rsync/SSH group instead. EOF propagation after a
  network partition depends on transport failure detection. Never claim
  immediate remote termination on a lost connection.

### Remote preparation at the head

1. **Enter by descriptor.** Starting from the trusted remote home FD,
   validate the base, key, generation, `input`, root name and each final
   relative cwd component. Reject absolute paths, empty segments, NUL,
   `.` and `..` (the root cwd has zero components). For **each** component
   call [`openat`](https://man7.org/linux/man-pages/man2/open.2.html)
   on the previous FD with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC | O_RDONLY`.
   Check type, ownership and the expected generation identity with `fstat`.
   A single no-follow open of a multi-component string protects only its last
   component. Use `fchdir` on the final pinned FD before tools or jobs start.
   Never reopen a reconstructed pathname. Refuse symlinks at any depth,
   changed identity or failed traversal before execution. Use the same
   walk plus `mkdirat` for private output roots.
2. **Isolate Cargo artifacts.** Resolve the profile's `cargo_target_dir`
   only beneath fresh `G/out`. Keep [both Cargo directories](https://doc.rust-lang.org/cargo/reference/build-cache.html)
   generation-specific. Set `CARGO_TARGET_DIR` and `CARGO_BUILD_TARGET_DIR`
   to that new target and `CARGO_BUILD_BUILD_DIR` to fresh `G/build` before
   any Cargo subprocess. Older Cargo defaults its intermediates to the
   isolated target. Never seed these directories from another generation.
   Reserve those variables against forwarding. Reject explicit remote Cargo
   `--target-dir`, `--artifact-dir` or `--config` overrides (including
   attached forms) that could redirect outputs. Apply these rules to
   recognized shell invocations as well. Shared dependency downloads are
   allowed. Arbitrary programs that deliberately redirect their own caches
   are outside the managed Cargo guarantee.
3. Add the remote account's Cargo bin directory ahead of PATH. Apply profile
   jobs, nice and forwarded variables. Respect a checked-in
   `rust-toolchain.toml` or `rust-toolchain`. Without a pin, prefer the
   submitter's detected release via `RUSTUP_TOOLCHAIN` when rustup is
   available. Default `CARGO_TERM_COLOR=always` only for a terminal with
   no explicit value.
4. Repeat the disk and quota checks on the actual input, build and target
   filesystems at admission and after fetch. For both preflight and runtime
   measure allocated bytes across B including pending generations with
   [`du -skx`](https://man7.org/linux/man-pages/man1/du.1.html) under
   `LC_ALL=C`, multiplying the first field by 1024. Restrict managed
   storage to that filesystem for single-filesystem accounting. A failed
   required measurement or breached gate yields 75. Report usage, budget
   and cleanup options.
5. On Linux parse exactly [`MemAvailable:` in `/proc/meminfo`](https://docs.kernel.org/filesystems/proc.html#meminfo).
   Require a nonnegative integer in kB and multiply by 1024 with overflow
   checks. This estimates memory usable without swapping and can overstate
   a container's allowance. On macOS use `host_statistics64(HOST_VM_INFO64)`
   and runtime page size to estimate free plus inactive pages. Label it
   an estimate and avoid double-counting [speculative pages](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/mach/vm_statistics.h).
   Missing or malformed required data yields 75. Below the floor, retain
   the head, wait interruptibly, sample every 15 s and report initially
   and every 300 s. Equality admits. Recheck disk after this wait.
6. For Cargo jobs verify `cargo` and `rustc --version` in the generation.
   Missing toolchains and confirmed unavailable required dependencies give
   69. If enabled, run [`cargo fetch -q`](https://doc.rust-lang.org/cargo/commands/cargo-fetch.html)
   with null stdin. Respect explicit offline/frozen constraints. Warn on
   fetch failure when a cached build could still work. For offline jobs,
   confirm dependency availability with matching manifest, feature and
   target settings via [Cargo metadata](https://doc.rust-lang.org/cargo/commands/cargo-metadata.html)
   in offline mode. Only classify confirmed missing dependencies as 69.
   Preserve actual compiler and test exits. Non-Cargo jobs need no Rust
   installation. Machine-specific package lists, synthetic pkg-config
   stubs and forced linker overrides are outside the generic executor.
7. Use the same process-group cancellation for preparatory subprocesses.
   Print the effective cwd, toolchain if relevant, nice, jobs and measured
   budgets to stderr. Spawn through the common supervisor. All remote
   tickets and completion records live in the remote lane.

### Remote observation

A plain status probes each configured profile in name order after releasing
all local guards. Run only the already installed binary with remote state
and marker set, using `status --local --json` for its main queue. No install,
sync, mkdir or writable probe. Apply the [shared SSH policy](#one-ssh-policy)
with null stdin, the 3-second connect timeout and an 8-second overall deadline,
killing and reaping overdue clients. Limit captured bytes and concurrent
probes. Distinguish unavailable, never installed, unreadable and timeout
in text and JSON. Never substitute a local queue or let warnings corrupt
JSON. Local `wait`, `cancel` and `logs` never probe hosts.

## Acceptance plan

Run Linux and macOS jobs at the MSRV and current stable with a committed
lockfile. Run heavier stress suites separately. Invoke an installed queue
wrapper outside the harness. Use absolute paths for the reference and
candidate executables, a fresh private fixture directory per test and
a synthetic PATH for helpers. Clear inherited `BUILDQ_ACTIVE_JOB`,
`BUILDQ_REMOTE` and target overrides in fixture children. Make fallback
roots private too. Never point tests at a live user queue. Compare the
installed reference read-only, skip its external probes via `--local`
and never invoke its host-specific mode.

```sh
buildq --fast -- cargo check --locked --offline --all-targets
buildq -- cargo test --locked --offline
buildq -- cargo test --locked --offline --test stress -- --ignored --test-threads=1
buildq -- cargo build --release --locked --offline
```

### Local differential and stress tests

| Exercise | Required observation |
| --- | --- |
| Argument corpus | Both command forms, reserved words, nested separators, empty/quoted/non-UTF-8 values, multiline scripts, inherited cwd, environment and streams. Compare exact argv bytes and exits for success, 42, 255, 126, 127 and child signals. Normalize only dynamic fields in text comparisons. |
| Guard | Test direct Cargo paths, toolchain overrides, every separate-value option, attached flags, aliases and filters on each side of `--`. Rejection returns 2 before state or transport access. |
| Mixed queue | Run Python head with Rust waiter and reverse. Test older sparse tickets, mtime/ctime fallback, exact second line, age boundaries, one-line quoting, ID reset, PID/ID collisions and legacy logs. Verify both implementations see one running head. |
| Admission invariants | Under real flocks inject `1-old.job`, a nonnumeric name, a 21-digit sequence, duplicate prefixes, a running non-head and two runners. Status must show all live entries and errors. Assert exit 1 and no new ticket, bypass or promotion. Repeat between head selection and supervisor recheck. Unlock the bad entry and verify recovery. |
| PID reuse | Keep the ticket locked while replacing submitter and supervisor identities with mismatched start times. Assert zero signals to bystanders, ticket-scoped Rust cancellation and refusal of unprovable legacy targets. Exercise both sides of handoff. Never invoke Python cancel on a reused PID. |
| Interruptibility | Stop a holder of `queue.lock` or remote `.lock`. Send INT and TERM separately during acquisition, including status and handoff. Require exit 130 or 143 within one second while the holder stays stopped. Inject mixed signal batches in every order and assert the same precedence and fixed deadline. |
| Exec | Compare nested and supervised paths with a missing binary (127), no execute bit (126), executable shell text without shebang (1 and no side effect), empty PATH elements and a denied first candidate followed by a working one. |
| Migration | Compare Python with Rust on a dash-prefixed fixture with and without `--`, `wait 1 2`, `cancel 1 2` in an empty lane and `wait --help`. Verify Rust errors 2 or help 0 without queue access. With a nonexistent relative target and an impossible floor require Python success and Rust 75, no child launch or directory creation in Rust. Repeat with an existing parent and sufficient space. |
| FIFO | Hold a gated head. Release 64 simultaneous submitters, record actual sorted ticket order under the guard, then open the gate. Repeat 20 rounds. Assert identical start order, no overlapping in-lane intervals and no missing jobs. Demonstrate overlap across main, fast and a custom lane, and shared fast aliases. |
| Crash reaping | Inject death before and after lock, partial write, enqueue and handoff. SIGKILL waiting submitters. Verify unlocked entries disappear on the next mutation and never in status. A live lock with dead, EPERM or recycled PID stays. A malformed live ticket must prevent a second runner. |
| Supervision | Check SID, PGID, inherited nice 15 and floor 10. Trap each signal in a leader and worker. Let the leader exit early and a grandchild ignore TERM. Require forwarding, five-second escalation, no live group members and the original signal result. Flood signals during spawn, verify no unrelated target or zombie child. |
| Submitter loss | Kill the submitter after handoff. A second submission must wait, then see one valid end record even with closed output. Cancel a detached worker via its ticket. Inspect inherited FDs and prove a surviving background process cannot block admission. |
| Nested and observing | A same-lane wrapper execs once under the exact token. Stale tokens queue. Wait by ID, PID, relative directory, tilde and cwd. Add jobs during wait, reuse IDs, interrupt only the observer and check no-match exits. Cancel waiting and running jobs and inspect outcome, times and code. |
| Disk and history | Inject statvfs values with reserved blocks, fractions, equality, disabled thresholds, inaccessible probes and a missing relative target. Verify refusal never runs the command. Exercise ENOSPC, log rename interruption, ordering ties, malformed history and `--last 0`. |
| Read-only state | As an unprivileged user use read-only state, missing lock, unreadable lane, a stale file and unwritable temp roots. Compare directory entries, contents and mtimes before/after. Trace opens on Linux to exclude writes. Assert real path, reason, deterministic JSON and zero probes under `--local`. |
| Fallback | Deny primary, then runtime, then every candidate. Check custom basenames, lane suffixes, warning text, explicit state and no fallback after admission. Accept a safe 0755 UID parent with 0700 lane. Reject writable-by-others parents, symlinks and wrong ownership. |

Use pipes or marker barriers for ordering and a monotonic test watchdog for
hangs. The watchdog must terminate fixture groups and collect ticket,
process and log evidence. Repeat the handoff and exit race cases 1,000
times with recorded random seeds. Measure timeouts separately from child
failures.

### Remote tests without a network

- Load user, XDG, explicit and trusted repository fixtures. Verify field
  precedence, array replacement, unknown keys, invalid values, denied
  subcommands inside shell text, untrusted overrides and reserved paths.
- Substitute recording executables for Git, SSH, rsync, Cargo, rustc and
  disk probes. Have fake SSH launch the real internal entry locally with
  a disposable remote home. Check arguments and byte-exact streams, no
  unintended environment disclosure, quoting, pinned tools, auto/PATH
  modes, missing tools (69), sync failure (75) and a child exit 255.
- Integrate real local rsync against that transport. Compare dirty trees,
  ignored assets, exclusions, sibling paths, cwd mode, deleted inputs and
  same-basename repositories. Pause a job and prove a second transfer
  cannot modify it. Stop a lock holder and interrupt clients during reserve,
  receive and execution. Verify lock release and no replay.
- Inject free space, total usage and memory just below, at and above limits.
  Simulate malformed probes and advance a fake clock through 15 and 300 s.
  Verify no build starts before admission. Test fetch warnings, missing
  offline crates, disabled gates and preparation cancellation.
- Close stdin during request, queue, mirror contention, memory wait, fetch
  and execution. Simulate a broken output pipe, blocked consumer, stalled
  SSH, oversized frames and loss after child exit. Assert bounded shutdown,
  no replay, valid remote logs for admitted tickets and no leaked locks.
  Prove status never installs or syncs and times out independently.

#### Freshness and exclusion regressions

**Compiled output.** With real rsync, Cargo and a dependency-free binary
crate, upload generation A whose main prints
`A`. Change that byte to `B`, restore the original mtime to nanosecond
precision and verify identical length and timestamps before uploading B.
Use a different worktree as a gated head. Submit **B then A**, release the
head, build offline in each generation and execute each resulting binary.
Require stdout `B` then `A`, distinct cwd, target and intermediate paths,
and no prior fingerprints in either output tree. Repeat A then B and with
a custom target and a shared build-directory setting in project config.
Test that explicit attempts to override the output roots fail before
launch. A successful compiler exit or file comparison alone cannot pass.

**Exclusion invariant.** Populate every mandatory pattern, including nested
matches, a sibling extra, a worktree `.git` file and directory variants,
plus a user exclusion and allowed controls. For every permitted repository
overlay the merged argv must retain the exact mandatory and user rule
prefix. Its only possible additions are single negative filter arguments.
Check this property on generated valid overlays, including empty lists,
duplicates, globs, spaces and different orders. With real rsync inspect
the received trees and assert that the transferred path set is always a
subset of the baseline without the overlay. No protected file may arrive.
Require allowed controls to arrive whenever no configured rule matches them.

Test `!`, leading `+`, `-`, `H`, `S`, `P`, `R`, dot/colon merges,
`merge`, `dir-merge`, LF, CR and NUL in both user and trusted repository
inputs. Expect 2 and zero transport calls. An untrusted overlay, even one
containing invalid TOML, must never be parsed or affect the plan. Reject
extras resolving inside a protected ancestor.

A Linux design probe used local rsync and fresh Cargo output roots to
compile the equal-mtime pair in reverse order. The binaries printed B
then A. Four filter combinations retained the mandatory exclusions, and
a recording transport preserved spaces, both quotes and a backslash.
These are component checks. The full CLI and generated overlay tests are
release requirements.

#### Transport and recovery regressions

- Compare SSH argv across probe, reserve, receive, execution, cleanup and
  status after normalizing only deadlines, destination suffix and operation.
  Put a recording executable behind real rsync `-e` and round-trip spaces,
  apostrophes, double quotes and backslashes exactly. Check that no implicit
  config, host-key write, forwarding, proxy or local command can be enabled.
- Refuse a projected disk or quota breach before the first payload byte.
  Exercise two competing reservations, expiry, partial upload, lost receiver,
  disconnect after publication and refusal after a capacity change. Sweep
  with a fake clock. Verify reclamation of abandoned private generations,
  retention of a queued generation past expiry and no deletion of live,
  foreign or ambiguous entries. Race a claim against a sweep.
- Replace each directory in the requested cwd in turn with a symlink,
  including an intermediate component. Swap a directory after opening it.
  Assert rejection or execution in the pinned original directory, never in
  the replacement. No toolchain probe or command may enter an escaped path.
- Have a leader exit while a descendant in a new session keeps both
  output pipes open, first silent and then continuously writing. Verify
  pipe closure at 500 ms with scheduling tolerance, truncation reporting,
  one log, ticket release and acquisition of the mirror by the next job. Repeat with a blocked SSH sink and after TERM escalation. Clean up
  the detached fixture explicitly.

### Startup benchmark

On 2026-12-25 the Linux x86-64 development host produced the following
warm wall times in milliseconds (median / nearest-rank p95). Each case
pools 300 samples across three interleaved runs. See the
[benchmark report](benchmarks/README.md) for details and raw timings.

| Invocation | Rust release | Python reference |
| --- | ---: | ---: |
| `buildq --version` | 1.318 / 1.893 | unsupported |
| `buildq --help` | 0.725 / 1.548 | 40.672 / 49.168 |
| `buildq status --local` | 1.687 / 2.106 | 42.237 / 55.140 |
| `buildq -- true` | 4.045 / 5.070 | 50.126 / 64.158 |

Reproduce with a single harness under `buildq --fast --`, monotonic time
around spawn through wait, null stdio, an isolated initialized empty queue
on tmpfs, free-space checks disabled and an empty user config. Prime once
with `true`, rotate case order, discard five warmups per case and collect
100 successful samples each. Report median and nearest-rank p95. Verify
106 successful end records including priming and warmups.

For release, interleave Python and the Rust release executable, with
identical isolated state per executable. Repeat three times and record OS,
CPU, toolchain, filesystem, load and raw timings with the report. Target a
Rust median at most half the Python median and a lower p95 on each warm
case in the same run. Separately measure cold launch, durable logs on real storage,
100-ticket status, idle CPU and queue handoff latency under contention.
Track clean offline build time and release size. Treat semantic or locking
regressions as release blockers regardless of speed.
