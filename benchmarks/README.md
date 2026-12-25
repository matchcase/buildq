# Local measurements

December 25, 2026 · Linux x86-64 · AMD Ryzen AI 9 HX 370 · Rust 1.100.1 · Python 3.14.10

Run from the checkout with the installed Python CLI on PATH and a separate release executable in `target/release`.

```sh
buildq -- cargo build --release --locked --offline
TMPDIR=/tmp buildq --fast -- python3 -B benchmarks/startup.py
buildq --fast -- python3 -B benchmarks/queues.py
```

Both scripts accept the absolute reference executable as their first argument. They create disposable queues and never run remote operations. The clean offline release build took 22.59 seconds with an empty target directory on tmpfs. The stripped binary was 1,497,112 bytes.

## Startup

[Raw samples](linux-x86_64.json) include the kernel, toolchain and load averages at the start of each trial. The measurement spans process launch through wait on a monotonic clock. Each implementation uses its own initialized tmpfs directory with null stdio, empty config and disk gates disabled. Each trial rotates the interleaved case order, discards five warmups and retains 100 samples. Each executable produced 106 successful logs per trial, including the priming job.

The [main table](../README.md#startup-measurements) reports pooled medians and nearest-rank p95 values. Python has no version option. The comparable cases are help, local status and a queued no-op.

## Queue behavior

[Separate Btrfs measurements](queues-linux-x86_64.json) in milliseconds, median / p95. These are observations on one machine.

| Case | Samples | Rust | Python |
| --- | ---: | ---: | ---: |
| Help after file cache eviction request | 20 | 1.565 / 2.319 | 55.210 / 62.799 |
| Queued true with log on disk | 30 | 4.539 / 4.804 | 55.937 / 72.671 |
| Local status with 100 held tickets | 30 | 1.354 / 1.624 | 53.734 / 65.149 |
| Head release through waiter exit | 10 | 138.844 / 264.584 | 138.720 / 264.082 |

The cold case uses `POSIX_FADV_DONTNEED` on a private executable copy. Libraries and the interpreter may remain cached. Rust syncs log files and directories. The reference uses best-effort log writes. The handoff case varies release time across the 250 ms polling interval. Over a two-second idle wait Linux charged the waiting Rust process 0.00 CPU seconds and the Python process 0.01 at a 10 ms tick resolution.
