//! Release profile, metadata, notices, documentation, packaging, and CI checks.

use super::{assert_contains, read};

#[test]
fn release_profile_uses_fat_lto_single_codegen_stripped_and_static_crt() {
    let cargo = read("Cargo.toml");
    assert_contains(&cargo, "[profile.release]", "Cargo.toml");
    assert_contains(&cargo, "lto = \"fat\"", "Cargo.toml");
    assert_contains(&cargo, "codegen-units = 1", "Cargo.toml");
    assert_contains(&cargo, "strip = true", "Cargo.toml");

    let config = read(".cargo/config.toml");
    assert_contains(
        &config,
        "[target.x86_64-pc-windows-msvc]",
        ".cargo/config.toml",
    );
    assert_contains(&config, "target-feature=+crt-static", ".cargo/config.toml");
}

#[test]
fn windows_build_metadata_pins_file_and_product_version() {
    let build = read("crates/mail-ui/build.rs");
    assert_contains(&build, "FileVersion", "mail-ui/build.rs");
    assert_contains(&build, "ProductVersion", "mail-ui/build.rs");
    assert_contains(&build, "CARGO_PKG_VERSION", "mail-ui/build.rs");
}

#[test]
fn third_party_notices_cover_fonts_and_renderers_with_bundled_ofl() {
    let notices = read("THIRD_PARTY_NOTICES.md");
    for needle in [
        "Plus Jakarta Sans",
        "SIL Open Font License",
        "OFL-1.1",
        "BSD-3-Clause",
        "Apache-2.0",
        "tiny-skia",
        "resvg",
        "usvg",
        "LICENSES/OFL-1.1.txt",
    ] {
        assert_contains(&notices, needle, "THIRD_PARTY_NOTICES.md");
    }

    let ofl = read("LICENSES/OFL-1.1.txt");
    assert_contains(
        &ofl,
        "SIL OPEN FONT LICENSE Version 1.1",
        "LICENSES/OFL-1.1.txt",
    );
    assert_contains(&ofl, "Plus Jakarta Sans", "LICENSES/OFL-1.1.txt");
    assert_contains(&ofl, "Copyright", "LICENSES/OFL-1.1.txt");
    assert_contains(&ofl, "PERMISSION & CONDITIONS", "LICENSES/OFL-1.1.txt");
    assert_contains(&ofl, "DISCLAIMER", "LICENSES/OFL-1.1.txt");
}

#[test]
fn readme_documents_release_build_packaging_checksums_and_performance() {
    let readme = read("README.md");
    for needle in [
        "cargo build --release --target x86_64-pc-windows-msvc",
        "iCloud+",
        "SmartScreen",
        "Get-FileHash",
        "SHA256SUMS.txt",
        "cargo deny",
        "scripts/package-release.ps1",
        "docs/PERFORMANCE.md",
        "unsigned",
        "VC++",
        "WebView2",
    ] {
        assert_contains(&readme, needle, "README.md");
    }
}

#[test]
fn performance_doc_is_explicitly_pending_and_documents_the_benchmark() {
    let doc = read("docs/PERFORMANCE.md");
    for needle in [
        "not yet measured on Windows 11",
        "scripts/benchmark-windows.ps1",
        "perf_baseline",
        "cargo test -p mail-core --release --test perf_baseline",
        "Thunderbird",
        "400 MB",
        "Electron",
        "MainWindowHandle",
        "WorkingSet64",
        "FTS5",
    ] {
        assert_contains(&doc, needle, "docs/PERFORMANCE.md");
    }
}

#[test]
fn packaging_script_benchmark_script_and_ci_gate_exist() {
    let package = read("scripts/package-release.ps1");
    for needle in [
        "x86_64-pc-windows-msvc",
        "Get-FileHash",
        "SHA256SUMS.txt",
        "Compress-Archive",
        "m41l-windows-x64.zip",
        "LICENSES/OFL-1.1.txt",
        "THIRD_PARTY_NOTICES.md",
        "LICENSE",
        "_bmad",
        ".claude",
        "git ls-files",
        "ErrorActionPreference = 'Continue'",
    ] {
        assert_contains(&package, needle, "scripts/package-release.ps1");
    }

    let benchmark = read("scripts/benchmark-windows.ps1");
    for needle in [
        "x86_64-pc-windows-msvc",
        "MainWindowHandle",
        "WorkingSet64",
        "perf_baseline",
        "cargo test -p mail-core --release",
        "ErrorActionPreference = 'Continue'",
        "$activeMb = 'n/a'",
    ] {
        assert_contains(&benchmark, needle, "scripts/benchmark-windows.ps1");
    }

    let ci = read(".github/workflows/ci.yml");
    for needle in [
        "cargo test -p mail-render",
        "cargo test --workspace",
        "cargo deny check",
        "package-release.ps1",
        "actions/upload-artifact",
        "actions/download-artifact",
        "gh release create",
        "m41l-windows-x64.zip",
        "startsWith(github.ref, 'refs/tags/v')",
        "x86_64-pc-windows-msvc",
    ] {
        assert_contains(&ci, needle, ".github/workflows/ci.yml");
    }
}

#[test]
fn only_the_tag_release_job_can_write_contents() {
    let ci = read(".github/workflows/ci.yml");
    let (build_jobs, release_job) = ci
        .split_once("  release:")
        .expect("ci.yml must define a release job after the build/test jobs");
    assert!(
        !build_jobs.contains("contents: write"),
        "pull-request test/build jobs must not grant contents: write"
    );
    assert!(
        release_job.contains("contents: write"),
        "the tag release job needs contents: write"
    );
    assert!(
        release_job.contains("if: startsWith(github.ref, 'refs/tags/v')"),
        "the write-enabled release job must be tag-only"
    );
    assert!(
        release_job.contains("actions/download-artifact"),
        "the release job must download the packaged artifact"
    );
    assert!(
        release_job.contains("GH_REPO"),
        "the release job must set GH_REPO so gh resolves the repository"
    );
}
