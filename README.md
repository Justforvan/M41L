# m41 mail (M41L)

Native Windows 10/11 desktop email client built in Rust with local SQLite WAL storage and an Iced Light Calm workspace shell.

## Architecture

The Cargo workspace in this repository enforces an acyclic 3-crate graph:

- `crates/mail-render`: Pure leaf rendering and text-sanitization crate (no GUI, network, disk, or SQLite dependencies).
- `crates/mail-core`: Domain types, `%LOCALAPPDATA%\m41-mail\` protected directory lifecycle, redacted rotating logs, SQLite WAL writer and read-only query pool, local provider presets (`iCloud`, `Fastmail`, `Gmail`, `Custom`), live IMAP/SMTP TLS verification (`rustls` + `ring`), Windows Credential Manager storage, decoupled Sender Identities, and guarded account removal.
- `crates/mail-ui`: Native Windows Iced desktop shell (`m41-mail.exe`) with SID-scoped single-instance lock, centralized Light Calm tokens, Sign In / Account Setup (create and edit modes), Mailbox Preferences (accounts, live connection test, inline Sender Identities, guarded removal modal), and clean WAL checkpoint shutdown.

## iCloud+ Custom Email Domain Setup

Apple requires an App-Specific Password and your primary `@icloud.com` Apple ID for IMAP and SMTP authentication, even when you send mail from an iCloud+ Custom Email Domain.

1. Sign in at https://account.apple.com, open **Sign-In and Security -> App-Specific Passwords**, and generate a new App-Specific Password.
2. On the Sign In screen, select the local `iCloud` preset. This prefills `imap.mail.me.com:993` (SSL/TLS) and `smtp.mail.me.com:587` (STARTTLS) with no external lookup.
3. Enter your primary `@icloud.com` Apple ID in `Email` (used for IMAP and `smtp_username`) and paste the App-Specific Password in `Password`.
4. Enter your display name in `Name` and your custom domain address in `From` (Sender Identity), then click `Connect`.
5. To add more custom-domain aliases later, open `Preferences -> Accounts -> Identities`, add each alias, and choose a default identity.

## Building from Source (Windows `x86_64-pc-windows-msvc`)

Prerequisites:
- Rust toolchain (`1.89+`, `x86_64-pc-windows-msvc`) with Visual Studio C++ Build Tools
- `cargo-deny` for the license/advisory/source gate

Build and test:

```powershell
cargo test
cargo build --release --target x86_64-pc-windows-msvc
```

`cargo deny check` is a required CI gate and should pass before a release; it audits advisories, licenses, duplicate/wildcard bans, and crate sources against `deny.toml`.

The standalone executable is written to `target\x86_64-pc-windows-msvc\release\m41-mail.exe`. The release profile uses fat LTO, one codegen unit, symbols stripped, and the static MSVC CRT, so the unsigned binary runs without a VC++ Redistributable or any WebView2 runtime dependency.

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

Every push and pull request runs the release gate in `.github/workflows/ci.yml`:

- Linux: `cargo test -p mail-render` plus the host release audit (release profile, static CRT, version metadata, notices/OFL, README, private-file boundary, and production tracing-field rules).
- Windows: `cargo test --workspace`, `cargo deny check`, the `x86_64-pc-windows-msvc` release build, and `scripts/package-release.ps1`.
- Tag pushes (`v*`) upload the packaged `dist/` artifact and attach it to the GitHub release.

## Verifying Releases & Windows SmartScreen

Official release binaries are distributed unsigned alongside `SHA256SUMS.txt`.

Verify the SHA-256 digest before running `m41-mail.exe`:

```powershell
Get-FileHash .\m41-mail.exe -Algorithm SHA256
```

Compare the output hash against the corresponding entry in `SHA256SUMS.txt`. Because the standalone binary does not carry a commercial Authenticode signature, Windows Defender SmartScreen may display an "Unknown publisher" prompt on first launch; verify the checksum above and choose **More info -> Run anyway** only if the hash matches. The binary ships no telemetry and writes rotating logs (`5 MB x 3`) where denylisted structured fields (credentials, subjects, addresses, bodies, queries, filenames, remote-image URLs) are replaced with `[REDACTED]` even at `RUST_LOG=trace`; free-text log messages are source-audited so they carry no message data. This is a field-name and source audit, not a blanket guarantee: any new `?Debug` structured value must be checked against the field denylist before it is logged.

## Performance

[`docs/PERFORMANCE.md`](docs/PERFORMANCE.md) documents the Windows 11 baseline methodology, the exact commands, and the results table. `scripts/benchmark-windows.ps1` records stripped `.exe` size, cold-start-to-window time, idle/active working set, and the ignored 10,000-message FTS5 search and virtualized-page benchmark:

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\benchmark-windows.ps1
```

The baseline is not yet measured on Windows 11; the document intentionally leaves M41L numbers pending until the script runs on real hardware.

## License

Licensed under the GNU General Public License v3.0. See [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
