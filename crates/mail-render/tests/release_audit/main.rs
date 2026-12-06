//! Host-runnable release, licensing, documentation, and privacy source audit.
//!
//! Runs in CI on Linux: it reads the checked-out workspace and fails on a missing
//! release profile, static CRT, version metadata, notices/OFL text, README
//! sections, performance doc, packaging scripts, private agent files, or a
//! production `tracing::` call that logs a denylisted structured field name.

mod private_files;
mod release_checks;
mod source_scanner;

use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root above crates/mail-render")
        .to_path_buf()
}

fn read(relative: &str) -> String {
    let path = repo_root().join(relative);
    fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("cannot read {}: {err}", path.display()))
}

fn assert_contains(haystack: &str, needle: &str, label: &str) {
    assert!(
        haystack.contains(needle),
        "{label} must contain `{needle}`"
    );
}
