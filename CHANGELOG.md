# Changelog

## 0.1.0 · 2026-12-25

First standalone Rust release for Linux and macOS.

- Run foreground commands in a shared FIFO, with independent named lanes and a fast lane for small checks.
- Inspect queues without writing state. Wait for a snapshot, request cancellation by ticket, or read durable completion records as text or JSON.
- Keep a detached owner across submitter loss. Forward cancellation to the command group and enforce disk headroom before launch.
- Offload through named SSH profiles with preflight reservations, checksum transfers, isolated Cargo outputs and disconnect cancellation.
- Share canonical tickets with the Python CLI. Rust refuses to cancel legacy Python tickets without a verified process start time. Unknown leading flags and surplus selectors now return 2. A missing relative target directory now checks its nearest existing ancestor.

See [DESIGN.md](DESIGN.md) for the protocol and compatibility boundaries.
