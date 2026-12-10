# Changelog

All notable changes to M41L are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.0.0] - 2026-12-10

### Added

- Native Windows 10/11 desktop email client (`m41-mail.exe`) built with Rust (`edition 2024`, MSRV `1.89.0`), Iced (`0.14`), and a static MSVC CRT release binary with no VC++ Redistributable or WebView2 runtime dependency.
- Five-step first-run onboarding and four-step add-account flow with local presets for iCloud, Fastmail, Gmail, and Custom IMAP/SMTP servers, including iCloud+ Custom Email Domain setup and decoupled Sender Identities.
- Local SQLite WAL persistence with a dedicated read pool, 90-day windowed IMAP sync, IDLE and polling workers, JWZ-lite threading, FTS5 full-text search, and unified All Mailboxes browsing.
- Offline-capable thread triage (archive, move to trash, mark not junk, read/unread, star, permanent delete from trash) queued in SQLite and replayed in FIFO order on reconnect, with folder-scoped expunge tombstones.
- Plain-text composer, inline quick reply, local draft persistence with attachments, and a durable per-account outbox with SMTP submission (`lettre` + `rustls`/`ring`), crash recovery, and provider-aware Sent folder reconciliation.
- Zero-JavaScript HTML message sanitization (`ammonia`, `cssparser`, `html5ever`), opt-in SSRF-guarded remote images, CSP-hardened Browser Fallback HTML export, and attachment safe-open allowlist with Mark-of-the-Web staging.
- Windows Credential Manager storage, NTFS user-only DACL and reparse-point checks on `%LOCALAPPDATA%\m41-mail\`, rotating redacted logs (`5 MB x 3`), and redacted `Debug` implementations across PII-bearing types.
- Native Windows toast notifications with COM activation deep links, per-account and global mute toggles, single-instance named-pipe forwarding, responsive layout tiers, and keyboard focus navigation.
- Automated CI release gate (`cargo test`, `cargo deny check`, host release/privacy audit, static-CRT packaging with `SHA256SUMS.txt`) and recorded Windows 11 baseline benchmarks in `docs/PERFORMANCE.md`.

[Unreleased]: https://github.com/Justforvan/M41L/compare/v1.0.0...HEAD
[1.0.0]: https://github.com/Justforvan/M41L/releases/tag/v1.0.0
