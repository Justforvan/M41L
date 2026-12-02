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
- `cargo-deny` (optional, for license and advisory auditing)

Build and verify:

```powershell
cargo build
cargo test
cargo deny check
```

Release binary (static MSVC CRT, fat LTO, stripped):

```powershell
cargo build --release
```

The standalone executable is written to `target\release\m41-mail.exe`.

## Verifying Releases & Windows SmartScreen

Official release binaries are distributed unsigned alongside `SHA256SUMS.txt`.

Verify the SHA-256 digest before running `m41-mail.exe`:

```powershell
Get-FileHash .\m41-mail.exe -Algorithm SHA256
```

Compare the output hash against the corresponding entry in `SHA256SUMS.txt`. Because the standalone binary does not carry a commercial Authenticode signature, Windows Defender SmartScreen may display an "Unknown publisher" prompt on first launch; verify the checksum above and choose **More info -> Run anyway** only if the hash matches.

## License

Licensed under the GNU General Public License v3.0. See [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
