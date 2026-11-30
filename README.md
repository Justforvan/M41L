# m41 mail (M41L)

Native Windows 10/11 desktop email client built in Rust with local SQLite WAL storage and an Iced Light Calm workspace shell.

## Architecture

The Cargo workspace in this repository enforces an acyclic 3-crate graph:

- `crates/mail-render`: Pure leaf rendering and text-sanitization crate (no GUI, network, disk, or SQLite dependencies).
- `crates/mail-core`: Domain types, `%LOCALAPPDATA%\m41-mail\` protected directory lifecycle, redacted rotating logs, SQLite WAL writer, and read-only query pool.
- `crates/mail-ui`: Native Windows Iced desktop shell (`m41-mail.exe`) with SID-scoped single-instance lock, centralized Light Calm tokens, and clean WAL checkpoint shutdown.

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
