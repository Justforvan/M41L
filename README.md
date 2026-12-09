# M41L

[![CI](https://github.com/Justforvan/M41L/actions/workflows/ci.yml/badge.svg)](https://github.com/Justforvan/M41L/actions/workflows/ci.yml)
[![License: GPL-3.0-only](https://img.shields.io/badge/license-GPL--3.0--only-blue.svg)](LICENSE)

Native Windows 10/11 desktop email client built in Rust with local SQLite WAL storage and an Iced desktop shell. M41L connects directly to your IMAP and SMTP servers without a cloud proxy or telemetry.

Website: [m41l.my.id](https://m41l.my.id/) | Releases: [GitHub Releases](https://github.com/Justforvan/M41L/releases)

## What M41L Includes

- Five-step first-run onboarding and four-step add-account flow with local presets for iCloud, Fastmail, Gmail, and Custom IMAP/SMTP servers
- Unified All Mailboxes view, 90-day windowed IMAP sync with IDLE and polling workers, JWZ-lite threading, and local FTS5 full-text search
- Offline thread triage (archive, move to trash, mark not junk, read/unread, star, permanent delete from trash) queued in SQLite and replayed in FIFO order on reconnect
- Plain-text composer, inline quick reply, local drafts with attachments, and a durable outbox with crash recovery and provider-aware Sent folder reconciliation
- Zero-JavaScript HTML email sanitization (`ammonia`, `cssparser`, `html5ever`), opt-in SSRF-guarded remote images, CSP-hardened browser fallback export, and safe-open attachment allowlist with Mark-of-the-Web staging
- Windows Credential Manager storage, user-only NTFS DACL and reparse-point guards, rotating redacted logs (`5 MB x 3`), native Windows toast notifications with deep links, and full keyboard focus navigation

## Architecture

The Cargo workspace enforces an acyclic three-crate dependency graph:

- `crates/mail-render`: pure leaf rendering, HTML/CSS sanitization, link validation, and attachment filename rules with no GUI, network, disk, or SQLite dependencies.
- `crates/mail-core`: domain types, `%LOCALAPPDATA%\m41-mail\` protected directory lifecycle, redacted rotating logs, SQLite WAL writer and read-only query pool, local provider presets (`iCloud`, `Fastmail`, `Gmail`, `Custom`), live IMAP/SMTP TLS verification (`rustls` + `ring`), Windows Credential Manager storage, sync engine, durable outbox, decoupled Sender Identities, and guarded account removal.
- `crates/mail-ui`: native Windows Iced desktop shell (`m41-mail.exe`) with SID-scoped single-instance lock, centralized Light Calm tokens, five-step onboarding, Edit Account, Mailbox Preferences (accounts, live connection test, inline Sender Identities, folder mapping, notifications, guarded removal modal), and clean WAL checkpoint shutdown.

## iCloud+ Custom Email Domain Setup

Apple requires an App-Specific Password and your primary `@icloud.com` Apple ID for IMAP and SMTP authentication, even when you send mail from an iCloud+ Custom Email Domain.

1. Sign in at [appleid.apple.com](https://appleid.apple.com/account/manage), open **Sign-In and Security -> App-Specific Passwords**, and generate a new App-Specific Password.
2. In M41L onboarding (or **Preferences -> Accounts -> Add account**), choose the local `iCloud` preset. M41L prefills `imap.mail.me.com:993` (SSL/TLS) and `smtp.mail.me.com:587` (STARTTLS) with no external lookup.
3. Enter your primary `@icloud.com` Apple ID and paste the App-Specific Password, then finish the connection test to save the account.
4. Open **Preferences -> Accounts -> Identities**, add your custom domain address (and any additional aliases), and choose your default sender identity.

## Building from Source (Windows `x86_64-pc-windows-msvc`)

Prerequisites:
- Rust toolchain (`1.89+`, `x86_64-pc-windows-msvc`) with Visual Studio C++ Build Tools
- `cargo-deny` for the license, advisory, and source gate

Build and test:

```powershell
cargo test --workspace
cargo build --release --target x86_64-pc-windows-msvc
```

`cargo deny check` is a required CI gate and must pass before a release. It audits advisories, licenses, duplicate/wildcard bans, and crate sources against [`deny.toml`](deny.toml).

The standalone executable is written to `target\x86_64-pc-windows-msvc\release\m41-mail.exe`. The release profile uses fat LTO, one codegen unit, stripped symbols, and the static MSVC CRT, so the unsigned binary runs without a VC++ Redistributable or any WebView2 runtime dependency.

## Release Packaging & Checksums

[`scripts/package-release.ps1`](scripts/package-release.ps1) builds the static-CRT MSVC release, refuses to package if any private `_bmad*`, `.agent*`, `.agents*`, or `.claude*` path is tracked, and assembles `dist/` with:

- `m41-mail.exe`
- `LICENSE`
- `THIRD_PARTY_NOTICES.md`
- `LICENSES/OFL-1.1.txt`
- `m41l-windows-x64.zip`, a recursive archive of the files above
- `SHA256SUMS.txt`, produced by `Get-FileHash -Algorithm SHA256` over every file in `dist/`, including the archive

Run it from the repository root:

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\package-release.ps1
```

`dist/` and its `SHA256SUMS.txt` are generated build outputs and are never committed. Tag releases attach `m41l-windows-x64.zip` together with `SHA256SUMS.txt`, `LICENSE`, and `THIRD_PARTY_NOTICES.md`; the full license tree, including `LICENSES/OFL-1.1.txt`, is inside the archive.

## Continuous Integration

Every push and pull request runs the release gate in [`.github/workflows/ci.yml`](.github/workflows/ci.yml):

- Linux: `cargo test -p mail-render --lib` plus the host release audit (release profile, static CRT, version metadata, notices/OFL, README, private-file boundary, and production tracing-field rules).
- Windows: `cargo test --workspace`, `cargo deny check`, the `x86_64-pc-windows-msvc` release build, version metadata verification, and `scripts/package-release.ps1`.
- Tag pushes (`v*`) upload the packaged `dist/` artifact and attach it to the GitHub release.

## Verifying Releases & Windows SmartScreen

Official release binaries are distributed unsigned alongside `SHA256SUMS.txt`.

Verify the SHA-256 digest before running `m41-mail.exe`:

```powershell
Get-FileHash .\m41-mail.exe -Algorithm SHA256
```

Compare the output hash against the corresponding entry in `SHA256SUMS.txt`. Because the standalone binary does not carry a commercial Authenticode signature, Windows Defender SmartScreen may display an "Unknown publisher" prompt on first launch. Verify the checksum above and choose **More info -> Run anyway** only if the hash matches.

M41L ships no telemetry and writes rotating logs (`5 MB x 3`) where denylisted structured fields (credentials, subjects, addresses, bodies, queries, filenames, remote-image URLs) are replaced with `[REDACTED]` even at `RUST_LOG=trace`. PII-bearing domain, request, and port types implement redacted `Debug` formatting, and free-text log messages are source-audited so they carry no message data.

## Performance

[`docs/PERFORMANCE.md`](docs/PERFORMANCE.md) documents the Windows 11 baseline methodology, exact commands, and measured results (30.56 MB stripped `m41-mail.exe`, 12.06 MB release zip, 1110 ms cold start to first window, 234.56 MB idle working set, 25.92 ms virtualized page at offset 5,000 in a 10,000-message mailbox). `scripts/benchmark-windows.ps1` reproduces the measurements locally:

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\benchmark-windows.ps1
```

## Security & Contributing

- Security issues: report privately via [SECURITY.md](SECURITY.md) and GitHub Private Vulnerability Reporting.
- Questions and ideas: start a thread in [GitHub Discussions](https://github.com/Justforvan/M41L/discussions).
- Bug reports and pull requests: read [CONTRIBUTING.md](CONTRIBUTING.md) and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
- Release history: see [CHANGELOG.md](CHANGELOG.md).

## License

Licensed under the GNU General Public License v3.0 (`GPL-3.0-only`). See [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
