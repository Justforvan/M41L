## Summary

<!-- Briefly explain what changed and why. -->

Fixes #

## Verification

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo test --workspace` (or `cargo test -p mail-render --lib` on Linux)
- [ ] `cargo test -p mail-render --test release_audit`
- [ ] `cargo deny check`
- [ ] Checked that new `tracing::` events and `Debug` impls do not log credentials, addresses, subjects, bodies, queries, filenames, or remote image URLs

## Screenshots (if UI changed)

<!-- Attach before/after screenshots for visual or layout changes. -->
