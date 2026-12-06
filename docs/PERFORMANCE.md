# Performance Baseline

M41L has no upfront hard performance caps. This document records the empirical
Windows 11 baseline for cold start, memory, binary size, and 10,000-message
search/scroll responsiveness. Every M41L row below is **not yet measured on
Windows 11**; the table must only be filled from a real
`scripts/benchmark-windows.ps1` run, never from estimates.

## Methodology

- **Host:** Windows 11 x86_64 (record the edition/build, CPU, RAM, and storage
  type next to the results).
- **Build:** the shipped release profile: `lto = "fat"`,
  `codegen-units = 1`, `strip = true`, and the static MSVC CRT
  (`-C target-feature=+crt-static`). No debug symbols, no debug assertions.
- **Cold start to first window:** a stopwatch starts immediately before
  `Start-Process`; the script polls `Process.MainWindowHandle` until it becomes
  nonzero and records the elapsed milliseconds. Only one M41L instance may be
  running, and the measurement is repeated after a reboot for the cold reading.
- **Idle working set:** `Process.WorkingSet64` after ten seconds with no
  interaction, with the mailbox visible.
- **Active working set:** `Process.WorkingSet64` after focusing the window and
  sending five `Page Down` presses through the mailbox list, so the measured
  working set includes one virtualized page plus scroll churn. If window
  activation or the key probe fails, the script reports `n/a` instead of
  reusing the idle value.
- **10,000-message FTS5 search:** the ignored `mail-core` integration benchmark
  seeds 10,000 threads and messages into a temporary SQLite database, indexes
  sender/subject/body in FTS5, then times one `MATCH` search that returns 50
  threads through the production read pool (`CoreHandle::list_threads_page`).
- **Virtualized page:** the same benchmark times one page at offset 5,000
  (30 rows) through the production read pool.
- **References:** Thunderbird is widely reported at roughly 400 MB idle; Electron
  clients commonly sit in the 300–800 MB range. These are comparison context,
  not M41L measurements.

## Exact commands

Run from the `m41l` repository root on Windows 11:

```powershell
cargo build --release --target x86_64-pc-windows-msvc
powershell -ExecutionPolicy Bypass -File .\scripts\benchmark-windows.ps1
```

The script prints a Markdown table ready to paste below. To run only the
10,000-message benchmark:

```powershell
cargo test -p mail-core --release --test perf_baseline -- --ignored --nocapture
```

The normal `cargo test` suite does not run `perf_baseline`; the test is
`#[ignore]` so CI and local test runs stay fast.

## Results

| Metric | M41L | Reference |
|---|---:|---:|
| Stripped `m41-mail.exe` size | not yet measured on Windows 11 | — |
| Cold start to first window | not yet measured on Windows 11 | — |
| Idle working set | not yet measured on Windows 11 | Thunderbird ~400 MB idle |
| Active working set (5 x Page Down) | not yet measured on Windows 11 | Electron clients ~300–800 MB |
| FTS5 search, 10,000 messages, 50 matches | not yet measured on Windows 11 | — |
| Virtualized page, 10,000 messages, 30 rows | not yet measured on Windows 11 | — |

**Status:** pending a Windows 11 run. The numbers above are intentionally absent
until `scripts/benchmark-windows.ps1` executes on real hardware; fabricated or
estimated values are not acceptable for this baseline.
