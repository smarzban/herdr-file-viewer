//! The release workflow's contract, asserted as text (mirrors tests/manifest.rs): it triggers on
//! version tags, builds the four published targets (incl. x86_64-pc-windows-msvc, preview —
//! T-10), guards the tag against the crate version, and publishes a SHA256SUMS. These are the
//! invariants scripts/fetch-or-build.sh and fetch-or-build.ps1 rely on; GitHub Actions itself is
//! exercised by cutting a real tag (a manual verification step).

use std::fs;
use std::path::PathBuf;

fn workflow() -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/release.yml");
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

#[test]
fn triggers_on_version_tags() {
    let w = workflow();
    assert!(w.contains("tags:"), "release must be tag-triggered");
    assert!(w.contains("v*"), "release must trigger on v* tags");
}

#[test]
fn builds_the_four_published_targets() {
    let w = workflow();
    for triple in [
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "x86_64-unknown-linux-musl",
        "x86_64-pc-windows-msvc",
    ] {
        assert!(w.contains(triple), "release must build {triple}");
    }
}

#[test]
fn publishes_the_windows_exe_asset() {
    // AC-18: stage exact `file-viewer` binaries and assets for both Windows and Unix, and collect
    // only `file-viewer-*` in the publish job (never matching pre-rename `herdr-file-viewer-*`).
    let w = workflow();
    assert!(
        w.contains(r#"src="target/$triple/release/file-viewer.exe""#)
            && w.contains(r#"asset="file-viewer-$triple.exe""#),
        "release must stage the Windows binary as exact file-viewer-$triple.exe"
    );
    assert!(
        w.contains(r#"src="target/$triple/release/file-viewer""#)
            && w.contains(r#"asset="file-viewer-$triple""#),
        "release must stage Unix binaries as exact file-viewer-$triple"
    );
    assert!(
        w.contains("-name 'file-viewer-*'"),
        "publish job must collect file-viewer-* assets"
    );
    assert!(
        !w.contains("herdr-file-viewer-"),
        "release workflow must not reference pre-rename herdr-file-viewer-* assets"
    );
}

#[test]
fn does_not_declare_an_aarch64_windows_target() {
    // AC-N4: v1 targets x86_64-pc-windows-msvc only — no Windows-on-ARM in the matrix.
    assert!(
        !workflow().contains("aarch64-pc-windows"),
        "release must not declare an aarch64 Windows target"
    );
}

#[test]
fn publishes_a_sha256sums_file() {
    assert!(
        workflow().contains("SHA256SUMS"),
        "release must publish a SHA256SUMS for the binaries"
    );
}

#[test]
fn guards_the_tag_against_the_crate_version() {
    assert!(
        workflow().contains("Cargo.toml"),
        "release must verify the pushed tag matches Cargo.toml's version"
    );
}

#[test]
fn publishes_a_commit_marker() {
    let w = workflow();
    // The install script reads this marker to note when a checkout is ahead of the release it's
    // installing (herdr's checkout lacks tags), so the release must publish the built commit.
    assert!(
        w.contains("release/COMMIT") && w.contains("GITHUB_SHA"),
        "release must publish a COMMIT marker (the GITHUB_SHA it was built from)"
    );
}

#[test]
fn generates_validates_and_atomically_publishes_release_with_homebrew_formula() {
    let w = workflow();
    let (_, publish) = w
        .split_once("\n  publish:")
        .expect("release workflow must have a publish job");

    let checkout_pos = publish.find("actions/checkout@").expect(
        "publish job must checkout the tagged repo to run scripts/render-homebrew-formula.sh",
    );
    let download_pos = publish
        .find("actions/download-artifact@")
        .expect("publish job must download build artifacts");
    assert!(
        checkout_pos < download_pos,
        "publish job must checkout before downloading artifacts so checkout does not wipe artifacts"
    );

    let sums_pos = publish
        .find("release/SHA256SUMS")
        .expect("publish job must assemble release/SHA256SUMS");
    let render_pos = publish
        .find("sh scripts/render-homebrew-formula.sh")
        .expect("publish job must invoke scripts/render-homebrew-formula.sh");
    let ruby_pos = publish
        .find("ruby -c release/file-viewer.rb")
        .expect("publish job must syntax-check release/file-viewer.rb with ruby -c");
    assert!(
        sums_pos < render_pos && render_pos < ruby_pos,
        "publish job must assemble SHA256SUMS, render file-viewer.rb, then run ruby -c"
    );

    let draft_create_pos = publish
        .find("--draft ")
        .expect("publish job must create new releases as --draft before uploading assets");
    let upload_pos = publish
        .find("gh release upload")
        .expect("publish job must upload release/*");
    let created_guard_pos = publish
        .find(r#"if [ "$created_draft" = 1 ]; then"#)
        .expect("publish job must only undraft releases created by this run");
    let undraft_pos = publish
        .find("--draft=false")
        .expect("publish job must publish the release (--draft=false) only after upload completes");
    assert!(
        ruby_pos < draft_create_pos
            && draft_create_pos < upload_pos
            && upload_pos < created_guard_pos
            && created_guard_pos < undraft_pos,
        "publish job must validate formula, create draft, upload all assets, then conditionally undraft"
    );
}
