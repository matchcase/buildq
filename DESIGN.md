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

## Queue protocol

Use stable [`File::lock` and `File::try_lock`](https://doc.rust-lang.org/std/fs/struct.File.html#method.lock).
Their current Unix implementation uses BSD `flock`. This is an advisory
whole-file protocol on local Unix filesystems. POSIX `fcntl` record locks have
different ownership semantics. [Linux](https://man7.org/linux/man-pages/man2/flock.2.html)
and [Darwin](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/flock.2.html)
share a lock across duplicated or inherited descriptors. Close the last copy
to release it. Explicit unlock on any copy can release it prematurely.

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
{"command":"cargo","argv":["cargo","check"],"directory":"/work/sample","queued":1800000000.25,"pid":4201}
running
```

Here and in history, timestamps are Unix seconds with fractional precision.
`command` is the program name on a ticket. `pid` identifies the submitter.
New writers add optional `pid_start` and `cancel_v1:true` fields on line one.
Accept unknown fields and old records with just `command` and `directory`.
Keep raw argv and cwd for execution. For arbitrary Unix bytes encode the
Python filesystem surrogate escapes on disk (`\udc80` through `\udcff`).
Isolate this codec at the JSON string boundary, using a byte visitor for
unpaired escapes. Public JSON supplies replacement text and optional raw byte
arrays for affected values. Terminal displays escape control bytes.

### Admission and recovery

1. Take the lane's `queue.lock` exclusively. Use blocking `lock()` for a
   short snapshot, interruptible `try_lock()` retries for cancellable waits.
   Sort ticket names bytewise. The guard serializes publication, inspection,
   marker append and reaping. FIFO is defined by successful publication,
   independent of kernel lock wake order.
2. **Open each ticket afresh** and call `try_lock()` once. Never probe with
   the owner's descriptor or its clone. Success means abandoned, even if
   its old PID exists. A mutating scan unlinks it under the guard after
   verifying the inode. Read-only scans simply close and skip it.
   `TryLockError::WouldBlock` means live. Any other error is a diagnostic,
   never evidence of death. A locked malformed record blocks admission and
   appears as an error in status. A partial unlocked ticket is recoverable.
3. Check positive PIDs with [`kill(pid, 0)`](https://man7.org/linux/man-pages/man2/kill.2.html).
   EPERM means possibly alive and ESRCH means the submitter is gone. Compare
   process start identity where available. A missing or reused PID **cannot**
   invalidate a held flock. The detached worker may own it. Distinguish
   submitter health from job state.
4. If the live head has the running line and its exact filename matches
   `BUILDQ_ACTIVE_JOB`, release guard and scan handles, restore ordinary
   signal state and call `execvp` directly. No second ticket, disk check,
   session or end record. A stale token or a different lane queues normally.
5. Otherwise use one plus the largest live numeric prefix, or **1** when
   empty. Check overflow. Generate 16 random bytes as lowercase hex and
   create `<20-digit-seq>-<rand>.job` exclusively, retrying collisions.
   Take its exclusive lock and write and flush line one before releasing
   the guard. Keep that same open file description throughout ownership.
   A crash anywhere here leaves either no entry or an unlocked entry.
6. If behind, report the number ahead, head command (first 100 characters)
   and directory. On a local main wait also suggest `--light`. Scan immediately
   and then every 250 ms outside the guard, waking earlier on signals. Only
   the first live ticket can advance. At the head hand ownership to the
   supervisor, which verifies the head under the guard, appends and flushes
   the marker and updates mtime. Record `started` here, before disk and
   preparation. Announce elapsed queue time after a wait.
7. Release the guard before output, sleep, preparation, execution or log
   I/O. Keep the ticket locked through recording the result. Close it on
   completion. Subsequent mutating scans reap it, exactly as for a crash.
   No timeouts on live tickets. A stopped owner still holds its place.

No backoff can change FIFO. Scans cost O(n log n) for n entries and use
one probe descriptor at a time. Idle queues have no polling process.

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

```text
queue: <state> (main lane)
#1    running   1m08s  cargo check  in /work/sample  pid 4201
#2    waiting      4s  cargo test --lib  in /work/sample  pid 4202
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
delivery or a concurrent disappearance, 1 for no match. Cancellation requests
termination, it does not wait for completion.

For new tickets publish a per-ticket `<stem>.cancel` request (0600,
exclusive create, idempotent) under the guard after rechecking the live
inode. Both waiting submitter and detached supervisor check it at handoff,
before spawning and at most every 250 ms while active. Treat it as SIGTERM
and remove it when reaping. This also reaches a running build whose original
submitter has died, without signalling a recycled PID. External signals to
the submitter still work.

For legacy owners recheck the ticket, same UID, PID > 1, liveness and
process identity before sending SIGTERM. Use Linux
[`pidfd_send_signal`](https://man7.org/linux/man-pages/man2/pidfd_send_signal.2.html)
after opening the pidfd and checking [start ticks](https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html)
or Darwin `proc_pidinfo` start time and a final PID check. Reject a process
born after publication, unrelated executable or ambiguous identity. Warn
and skip if unverifiable. A legacy PID alone cannot prove ownership, and
a final plain `kill` on systems without pidfds retains a small reuse race.

## Supervision, refusal and completion

```text
shell -> submitter (ticket PID, waits and relays)
             -> detached supervisor (new SID, owns ticket and final log)
                    -> command (new SID and PGID, nice >= 10)
                           -> workers in the command's group
```

### Handoff and signal handling

Install INT, TERM and HUP handling before enqueue. Use `signal-hook`'s
`SignalDelivery::with_pipe` over a Unix stream pair with `SignalOnly` and
poll its read end alongside SIGCHLD notifications, control pipes and
monotonic deadlines. Restore normal SIGCHLD reaping if initially ignored.
Drain pending bits and retry interrupted syscalls. No allocation, printing,
filesystem mutation or waiting inside handlers.

- While waiting, a signal stops submission. Print signal number, elapsed
  wait and the first 120 characters of the quoted command, explicitly
  saying the command never ran. Persist `cancelled-waiting` and release.
- At the head, block the three cancellation signals across the handoff,
  drain previously delivered requests and launch the same executable in a
  private supervisor mode via `Command`. Start a new session in
  [`pre_exec`](https://doc.rust-lang.org/std/os/unix/process/trait.CommandExt.html#tymethod.pre_exec)
  using [`setsid`](https://man7.org/linux/man-pages/man2/setsid.2.html).
  Pass the held ticket and any required control descriptors through this
  exec only, clearing CLOEXEC in the child. Validate the inherited descriptor
  against the ticket inode, reinstate CLOEXEC and read the immutable request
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
  **five-second** monotonic deadline. Record the last delivered cancellation
  signal as in the reference. Continue escalation even if the leader exits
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
{"id":1,"command":["cargo","check"],"directory":"/work/sample","queued":1800000000.25,"started":1800000002.5,"ended":1800000007.75,"exit":0,"outcome":"finished"}
```

| Outcome | Point of completion |
| --- | --- |
| `cancelled-waiting` | Signal or remote disconnect before admission, null start. |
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
