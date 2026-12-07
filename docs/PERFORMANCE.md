# Performance Baseline

M41L has no upfront hard performance caps. This document records the empirical
Windows 11 baseline for cold start, memory, binary size, and 10,000-message
search/scroll responsiveness measured from a real `scripts/benchmark-windows.ps1`
run on Windows 11 hardware.

## Methodology

- **Host:** Windows 11 IoT Enterprise LTSC Evaluation (Build 26100, 64-bit),
  Intel Core Ultra 9 185H (16C/22T), 31.6 GB RAM, Samsung NVMe SSD
  (`MZAL81T0HDLB-00BL2`).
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
  clients commonly sit in the 300-800 MB range. These are comparison context,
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

Measured on Windows 11 (2026-12-08, commit `710dd14`, release archive `m41l-windows-x64.zip` = 12.06 MB):

| Metric | M41L | Reference |
|---|---:|---:|
| Stripped `m41-mail.exe` size | 30.56 MB | - |
| Cold start to first window | 561 ms | - |
| Idle working set | 251 MB | Thunderbird ~400 MB idle |
| Active working set (5 x Page Down) | n/a (SendKeys Access Denied under UIPI) | Electron clients ~300-800 MB |
| FTS5 search, 10,000 messages, 50 matches | 715.26 ms | - |
| Virtualized page, 10,000 messages, 30 rows | 26.16 ms | - |

**Status:** measured on Windows 11 hardware via `scripts/benchmark-windows.ps1`
(10,000 messages seeded in 178 ms). Active working set reported `n/a` because
`SendKeys.SendWait` returned `Access is denied` under the non-elevated
automated session; run `scripts/benchmark-windows.ps1` interactively from a
standard desktop terminal to capture the active scroll working-set row as well.
