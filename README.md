<p align="center">
  <img src="assets/demo.avif" width="100%" alt="M41L promo preview: five-step account setup, zero-sidebar inbox with floating folder and account switchers, focused 920px thread reading with inline quick reply, and Windows 11 memory and binary-size measurements">
</p>

<div align="center">

# M41L

A native Windows desktop email client in Rust, with local SQLite storage and direct IMAP/SMTP.

<code>Windows 10/11 x64 · standalone .exe · no Electron, no WebView2, no cloud proxy</code>

[Website](https://m41l.my.id/) · [Download](#download) · [What it does](#what-it-does) · [iCloud+ setup](#icloud-custom-email-domain-setup) · [Performance](#performance) · [How it works](#how-it-works) · [Build](#build-from-source) · [Docs](#documentation) · [FAQ](#faq)

[![CI](https://github.com/Justforvan/M41L/actions/workflows/ci.yml/badge.svg)](https://github.com/Justforvan/M41L/actions/workflows/ci.yml)
[![License: GPL-3.0-only](https://img.shields.io/badge/license-GPL--3.0--only-0A67E9?style=flat-square)](LICENSE)
[![Platform: Windows 10/11 x64](https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-1A1C1E?style=flat-square)](#download)
[![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-424654?style=flat-square)](Cargo.toml)

</div>

---

M41L connects directly from your Windows machine to your IMAP and SMTP servers over mandatory TLS. Mail lives in a local SQLite WAL database with FTS5 full-text search, passwords stay in Windows Credential Manager, and the interface renders natively with Iced in one continuous canvas without sidebars, Electron, WebView2, cloud proxies, AI sidebars, or subscriptions.

The silent 19.6-second preview above shows the five-step account onboarding, zero-sidebar inbox switching, focused thread reading with inline quick reply, and the recorded Windows 11 baseline numbers.

## What it does

- Connects to iCloud, Fastmail, Gmail, and Custom IMAP/SMTP servers through a five-step first-run onboarding and four-step add-account flow, with local presets that make zero external lookup calls.
- Supports decoupled Sender Identities, so you can authenticate with a primary login (such as an `@icloud.com` Apple ID and App-Specific Password) while sending from one or more custom domain `From:` addresses.
- Syncs `Inbox`, `Sent`, `Archive`, `Trash`, and `Junk` via IMAP `IDLE` and configurable polling, caching full bodies for 90 days and headers for older mail while threading conversations locally.
- Keeps navigation on one flat canvas with zero layout shift: switch between All Mailboxes and individual accounts from the floating account popover, switch folders from the floating folder menu, and filter by Unread, Starred, or offline FTS5 search.
- Applies triage actions locally right away (archive, move to trash, mark not junk, read/unread, star, permanent delete from trash), queues them durably in SQLite across restarts, and replays them in FIFO order on reconnect.
- Strips JavaScript and blocks remote trackers in HTML emails through a pure-Rust sanitizer (`ammonia`, `cssparser`, `html5ever`), renders inline `cid:` raster images with pixel-bomb caps, and loads remote images only when you click `Load images` through an SSRF-guarded fetcher.
- Gives every HTML email a one-click `Plain-Text` toggle and a one-click `Open Original in Browser` export that writes a script-stripped, CSP-hardened temporary snapshot.
- Guards attachments with an allowlist of safe document and media types staged with fail-closed Mark-of-the-Web (`ZoneId=3`); executables, scripts, macro documents, and raw HTML/SVG hide `Open` and show `Save only`.
- Auto-saves plain-text drafts and inline Quick Replies locally, sends through a durable per-account outbox with crash recovery and provider-aware Sent reconciliation, and delivers Windows 10/11 Inbox-only toast notifications that jump straight to the thread.

## Download

Grab `m41l-windows-x64.zip` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/Justforvan/M41L/releases/latest) or [m41l.my.id](https://m41l.my.id/).

The release binary is compiled with fat LTO, one codegen unit, stripped symbols, and the static MSVC CRT, so `m41-mail.exe` runs standalone without a VC++ Redistributable or any WebView2 runtime dependency.

Official release binaries are distributed unsigned alongside `SHA256SUMS.txt`. Verify the SHA-256 digest before running `m41-mail.exe`:

```powershell
Get-FileHash .\m41-mail.exe -Algorithm SHA256
```

Compare the output hash against the matching entry in `SHA256SUMS.txt`. Because the standalone binary does not carry a commercial Authenticode signature, Windows Defender SmartScreen may display an "Unknown publisher" prompt on first launch; verify the checksum above and choose **More info -> Run anyway** only if the hash matches.

<details><summary>Release packaging and continuous integration</summary>

<br>

[`scripts/package-release.ps1`](scripts/package-release.ps1) builds the static-CRT MSVC release, refuses to package if any private `_bmad*`, `.agent*`, `.agents*`, or `.claude*` path is tracked, and assembles `dist/` with `m41-mail.exe`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `LICENSES/OFL-1.1.txt`, `m41l-windows-x64.zip`, and `SHA256SUMS.txt`:

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\package-release.ps1
```

`dist/` and its `SHA256SUMS.txt` are generated build outputs and are never committed. Every push to `main`, pull request, and `v*` tag runs [`.github/workflows/ci.yml`](.github/workflows/ci.yml):

- Linux runs `cargo test -p mail-render --lib` and the host release audit (release profile, static CRT, version metadata, notices/OFL, README, private-file boundary, and production tracing-field rules).
- Windows runs `cargo test --workspace`, `cargo deny check`, the `x86_64-pc-windows-msvc` release build, executable version verification, and `scripts/package-release.ps1`.
- Tag pushes (`v*`) attach `m41l-windows-x64.zip`, `SHA256SUMS.txt`, `LICENSE`, and `THIRD_PARTY_NOTICES.md` to the GitHub Release; the full license tree, including `LICENSES/OFL-1.1.txt`, is inside the archive.

</details>

## iCloud+ custom email domain setup

Apple requires an App-Specific Password and your primary `@icloud.com` Apple ID for IMAP and SMTP authentication, even when you send mail from an iCloud+ Custom Email Domain.

1. Sign in at [appleid.apple.com](https://appleid.apple.com/account/manage), open **Sign-In and Security -> App-Specific Passwords**, and generate a new App-Specific Password.
2. In M41L onboarding (or **Preferences -> Accounts -> Add account**), choose the local `iCloud` preset. M41L prefills `imap.mail.me.com:993` (SSL/TLS) and `smtp.mail.me.com:587` (STARTTLS) with no external lookup.
3. Enter your primary `@icloud.com` Apple ID and paste the App-Specific Password, then complete the live connection check to save the account.
4. Open **Preferences -> Accounts -> Identities**, add your custom domain address (and any additional aliases), and choose your default sender identity.

## Performance

Measured on Windows 11 (Intel Core Ultra 9 185H, 31.6 GB RAM, Samsung NVMe SSD, commit `253ff3b`, interactive desktop session, release archive `m41l-windows-x64.zip` = `12.06 MB`):

| Metric | M41L | Reference |
|---|---:|---:|
| Stripped `m41-mail.exe` size | 30.56 MB | - |
| Cold start to first window | 1110 ms | - |
| Idle working set | 234.56 MB | Thunderbird ~400 MB idle |
| Active working set (5 x Page Down) | 236.8 MB | Electron clients ~300-800 MB |
| FTS5 search, 10,000 messages, 50 matches | 709.33 ms | - |
| Virtualized page, 10,000 messages, 30 rows | 25.92 ms | - |

Reproduce the measurements locally with [`scripts/benchmark-windows.ps1`](scripts/benchmark-windows.ps1):

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\benchmark-windows.ps1
```

Methodology, hardware details, and exact commands are documented in [`docs/PERFORMANCE.md`](docs/PERFORMANCE.md).

## How it works

The Cargo workspace enforces an acyclic three-crate graph:

```text
IMAP / SMTP (rustls + ring + Windows OS cert store)
  |
  +-- crates/mail-core    SQLite WAL + FTS5 read pool, Windows Credential Manager,
  |                       90-day sync & IDLE workers, offline replay, durable outbox
  |
  +-- crates/mail-render  pure leaf HTML/CSS sanitizer, link checks, attachment safety
  |                       (zero GUI, network, disk, or SQLite dependencies)
  |
  +-- crates/mail-ui      Iced 0.14 native Windows shell (m41-mail.exe),
                          SID-scoped single-instance pipe, WinRT toast deep links
```

All local data lives under `%LOCALAPPDATA%\m41-mail\` with user-only NTFS DACL and reparse-point checks. Passwords are stored exclusively in Windows Credential Manager.

## Build from source

Prerequisites on Windows (`x86_64-pc-windows-msvc`):

- Rust toolchain `1.89+` with Visual Studio C++ Build Tools
- `cargo-deny` (`cargo install --locked cargo-deny`)

Build, test, and audit:

```powershell
cargo test --workspace
cargo deny check
cargo build --release --target x86_64-pc-windows-msvc
```

The standalone executable is written to `target\x86_64-pc-windows-msvc\release\m41-mail.exe`. `cargo deny check` audits advisories, licenses, banned crates (including `openssl-sys` and `aws-lc-rs`), and crate sources against [`deny.toml`](deny.toml).

## Documentation

| Need | Read |
|---|---|
| Windows 11 benchmark methodology and baseline numbers | [Performance](docs/PERFORMANCE.md) |
| Reporting a vulnerability privately and security scope | [Security Policy](SECURITY.md) |
| Local build setup, logging privacy rules, and PR checklist | [Contributing](CONTRIBUTING.md) |
| Release history | [Changelog](CHANGELOG.md) |
| Bundled font and third-party notices | [Third-Party Notices](THIRD_PARTY_NOTICES.md) |
| Community standards | [Code of Conduct](CODE_OF_CONDUCT.md) |

## FAQ

<details><summary><strong>Why does Windows SmartScreen show "Unknown publisher"?</strong></summary>

<br>

> Official release binaries are unsigned because the project does not ship with a paid commercial Authenticode certificate. Every release includes `SHA256SUMS.txt` generated in CI; compare `Get-FileHash .\m41-mail.exe -Algorithm SHA256` against that file before choosing **More info -> Run anyway**.

</details>

<details><summary><strong>Where are my emails and passwords stored?</strong></summary>

<br>

> Messages, drafts, attachments, and search indexes stay on your machine under `%LOCALAPPDATA%\m41-mail\` in SQLite WAL storage protected with user-only NTFS DACL checks. Account passwords live exclusively in Windows Credential Manager and are never written to a config file.

</details>

<details><summary><strong>Does M41L run JavaScript or load remote tracking pixels?</strong></summary>

<br>

> No. Incoming HTML passes through `ammonia`, `cssparser`, and a depth-bounded `html5ever` parser that strips scripts and blocks remote URLs by default. Remote images load only when you click `Load images` on a specific message, through an SSRF-guarded fetcher.

</details>

<details><summary><strong>Does M41L collect telemetry or log private email data?</strong></summary>

<br>

> M41L ships no telemetry and makes no background calls outside your configured mail servers. Local rotating logs (`5 MB x 3`) redact denylisted fields (credentials, subjects, addresses, bodies, queries, filenames, and remote-image URLs) even at `RUST_LOG=trace`, PII-bearing domain types implement redacted `Debug` formatting, and CI audits production `tracing::` calls on every change.

</details>

<details><summary><strong>Can I use iCloud+ Custom Email Domains or multiple aliases?</strong></summary>

<br>

> Yes. Sender Identities are decoupled from the IMAP/SMTP login credentials. Sign in with your primary `@icloud.com` Apple ID and App-Specific Password, then add custom domain aliases under **Preferences -> Accounts -> Identities** and pick a default sender.

</details>

<details><summary><strong>Does M41L support macOS, Linux, or OAuth 2.0?</strong></summary>

<br>

> v1.0 targets Windows 10/11 (`x86_64-pc-windows-msvc`) over direct IMAP and SMTP with app-specific passwords or standard server passwords. macOS/Linux builds and OAuth 2.0 are outside v1.0 scope.

</details>

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) first, and start a thread in [GitHub Discussions](https://github.com/Justforvan/M41L/discussions) for questions or larger design proposals. Report security issues privately as described in [SECURITY.md](SECURITY.md).

```powershell
cargo test --workspace
cargo deny check
```

## License

Licensed under the GNU General Public License v3.0 (`GPL-3.0-only`). See [LICENSE](LICENSE), [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md), and [`LICENSES/OFL-1.1.txt`](LICENSES/OFL-1.1.txt) for bundled Plus Jakarta Sans fonts.
