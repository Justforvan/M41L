# Contributing to M41L

Contributions are welcome. Before opening a pull request for a large design or feature change, start a thread in [GitHub Discussions](https://github.com/Justforvan/M41L/discussions) so we can agree on scope first.

## Prerequisites

- Windows 10 or Windows 11 (`x86_64-pc-windows-msvc`) for full workspace builds and tests
- Rust toolchain `1.89.0` or newer with Visual Studio C++ Build Tools
- `cargo-deny` (`cargo install --locked cargo-deny`)

Linux contributors can run the platform-independent `mail-render` crate tests and the release audit suite.

## Workspace Layout

M41L enforces an acyclic three-crate dependency graph:

- `crates/mail-render`: pure rendering, HTML/CSS sanitization, link validation, and attachment filename rules with no GUI, network, disk, or SQLite dependencies
- `crates/mail-core`: domain types, local SQLite WAL storage, Windows Credential Manager store, TLS IMAP/SMTP networking, sync engine, outbox worker, and service facade
- `crates/mail-ui`: Iced desktop UI (`m41-mail.exe`) and Windows platform integration (single-instance pipe, toast notifications, window chrome)

## Local Verification

Run these checks before submitting a pull request:

```powershell
cargo fmt --all -- --check
cargo test --workspace
cargo deny check
```

On Linux, run the render and audit gate:

```bash
cargo test -p mail-render --lib
cargo test -p mail-render --test release_audit
```

## Privacy and Logging Rules

M41L ships without telemetry and redacts private message data from logs.

- Never log passwords, email addresses, display names, subjects, message bodies, search queries, attachment filenames, or remote image URLs.
- Keep `Debug` implementations redacted on any new PII-bearing type.
- Run `cargo test -p mail-render --test release_audit` to verify the tracing field audit and public-tree boundary checks pass.

## Pull Request Process

1. Fork the repository and create a branch from `main`.
2. Keep each pull request focused on one change and include tests for non-trivial behavior.
3. Use clear conventional commit messages (`feat:`, `fix:`, `docs:`, `refactor:`, `test:`, `chore:`).
4. Fill out the pull request template and verify all CI checks pass (`Linux render tests and release audit` and `Windows workspace tests, deny, and package`).
5. Pull requests merge into `main` via squash or rebase after review.

## License

M41L is licensed under `GPL-3.0-only`. By submitting a contribution, you agree that your work will be licensed under the GNU General Public License v3.0. See [LICENSE](LICENSE).
