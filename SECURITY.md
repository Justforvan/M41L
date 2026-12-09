# Security Policy

## Supported Versions

Security fixes target the latest minor release on `main`.

| Version | Supported |
| --- | --- |
| 1.0.x | Yes |
| < 1.0 | No |

## Reporting a Vulnerability

Do not open a public GitHub issue or discussion for a suspected security flaw.

Report vulnerabilities privately through [GitHub Private Vulnerability Reporting](https://github.com/Justforvan/M41L/security/advisories/new).

Include enough detail to reproduce the problem:

- M41L version and Windows version
- Steps to reproduce or a minimal proof of concept
- Affected component and expected security impact

Never include real account passwords, app-specific passwords, session tokens, or private email contents in a report.

## Response Process

The maintainer acknowledges private reports within 7 days, investigates reproducibility and impact, and coordinates disclosure once a fix is ready to ship.

## Security Scope

Reports are especially welcome for issues in these parts of M41L:

- IMAP and SMTP TLS or STARTTLS negotiation (`rustls`, `ring`, `rustls-platform-verifier`)
- Windows Credential Manager integration and secret handling
- Local SQLite storage, NTFS user-only DACL checks, and junction/reparse-point guards
- HTML and CSS sanitization (`ammonia`, `cssparser`, `html5ever`) and Browser Fallback CSP isolation
- Opt-in remote image fetching and SSRF protection
- Attachment filename sanitization, safe-open allowlist enforcement, and Mark-of-the-Web staging
- Log redaction and PII exposure in `tracing` events or `Debug` output

## Unsigned Release Binaries and SmartScreen

Official Windows releases are distributed unsigned alongside `SHA256SUMS.txt`. A Windows Defender SmartScreen "Unknown publisher" prompt on first launch is expected behavior and not a security vulnerability. Always verify the downloaded archive and executable against `SHA256SUMS.txt` from the matching GitHub Release before running `m41-mail.exe`.
