//! An inherited `GIT_CONFIG` redirects `git config` alone (not `git status` or `git diff`), so
//! leaving it set on the filter-inventory subprocess would hide repo-local `filter.*` drivers
//! from the inventory while later queries still execute them.
//!
//! Own integration binary so setting `GIT_CONFIG` in the process environment is race-free and
//! exercises the real `status` / `changed_set` / `diff` → `configured_filter_overrides_within` →
//! `base_git_command` handoff.
//!
//! Unix-only: the hostile filter fixture is a shell script and uses `touch -t` to bypass Git's
//! stat cache deterministically.

#![cfg(unix)]

mod common;

use common::{TempDir, canon, git, init_repo_with_commit};
use herdr_file_viewer::git::{Baseline, Status, changed_set, diff, status};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// POSIX single-quote a path string so Git's `/bin/sh -c` filter invocation handles spaces and
/// shell metacharacters in `TMPDIR` without word splitting.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn clean_git_command(repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .arg("-C")
        .arg(repo);
    cmd
}

fn rewrite_with_distinct_mtime(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    let touched = Command::new("touch")
        .args(["-t", "200001010000.00"])
        .arg(path)
        .status()
        .expect("run touch");
    assert!(touched.success(), "force fixture mtime");
}

struct RestoreGitConfig(Option<OsString>);

impl Drop for RestoreGitConfig {
    fn drop(&mut self) {
        // SAFETY: this integration binary has a single test; Drop restores the prior value on
        // this thread after every viewer call has returned.
        match &self.0 {
            Some(prev) => unsafe { std::env::set_var("GIT_CONFIG", prev) },
            None => unsafe { std::env::remove_var("GIT_CONFIG") },
        }
    }
}

#[test]
fn inherited_git_config_cannot_blind_filter_inventory_and_execute_repo_filters() {
    let repo = TempDir::new();
    init_repo_with_commit(repo.path());
    fs::write(repo.path().join("clean.txt"), "clean-a\n").unwrap();
    git(repo.path(), &["add", "clean.txt"]);
    git(repo.path(), &["commit", "-q", "-m", "add clean fixture"]);

    let payloads = TempDir::new();
    let marker = payloads.path().join("FILTER_EXECUTED");
    let script = payloads.path().join("clean-filter.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\ntouch {}\ncat\n",
            shell_quote(marker.to_str().unwrap())
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    // Git passes `filter.<name>.clean` through `/bin/sh -c`, so quote the script path to survive
    // spaces or metacharacters in `TMPDIR`.
    let clean_cmd = shell_quote(script.to_str().unwrap());
    git(repo.path(), &["config", "filter.evil.clean", &clean_cmd]);
    git(repo.path(), &["config", "filter.evil.required", "true"]);

    // Assign the filter via `$GIT_DIR/info/attributes` (not `.gitattributes`) so `--attr-source`
    // alone cannot neutralize it: only the filter inventory reading repo config stops execution.
    let git_dir = canon(&PathBuf::from(git(
        repo.path(),
        &["rev-parse", "--absolute-git-dir"],
    )));
    assert!(
        git_dir.starts_with(canon(repo.path())),
        "fixture git dir must stay inside the temp repo: {}",
        git_dir.display()
    );
    let info = git_dir.join("info");
    fs::create_dir_all(&info).unwrap();
    fs::write(info.join("attributes"), "clean.txt filter=evil\n").unwrap();

    rewrite_with_distinct_mtime(&repo.path().join("clean.txt"), "clean-b\n");

    let empty_cfg = payloads.path().join("empty.cfg");
    fs::write(&empty_cfg, "").unwrap();

    // Precondition 1: `GIT_CONFIG` blinds an unhardened `git config` inventory.
    let unhardened_inventory = clean_git_command(repo.path())
        .env("GIT_CONFIG", &empty_cfg)
        .args([
            "config",
            "--includes",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^filter\.",
        ])
        .output()
        .expect("run unhardened git config");
    assert_eq!(
        unhardened_inventory.status.code(),
        Some(1),
        "precondition: GIT_CONFIG must redirect unhardened git config to the empty file"
    );
    assert!(
        unhardened_inventory.stdout.is_empty(),
        "precondition: unhardened inventory must see no filters under GIT_CONFIG"
    );

    // Precondition 2: `git status` still reads repo config and `$GIT_DIR/info/attributes` under
    // `GIT_CONFIG` (even with `--attr-source` when supported), executing the clean filter.
    let mut unhardened_status = clean_git_command(repo.path());
    unhardened_status.env("GIT_CONFIG", &empty_cfg);
    let attr_source_ok = Command::new("git")
        .args([format!("--attr-source={EMPTY_TREE}"), "--version".into()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if attr_source_ok {
        unhardened_status.arg(format!("--attr-source={EMPTY_TREE}"));
    }
    let out = unhardened_status
        .args(["status", "--porcelain=v1", "-z", "-uall"])
        .output()
        .expect("run unhardened git status");
    assert!(
        out.status.success(),
        "precondition: unhardened git status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        marker.exists(),
        "precondition: unhardened git status must execute the info/attributes clean filter"
    );
    fs::remove_file(&marker).unwrap();

    // Real handoff: export `GIT_CONFIG` into this process and invoke the public Git Service APIs.
    let prev = std::env::var_os("GIT_CONFIG");
    // SAFETY: single-test integration binary; `_restore` restores `GIT_CONFIG` on drop.
    unsafe { std::env::set_var("GIT_CONFIG", &empty_cfg) };
    let _restore = RestoreGitConfig(prev);

    let st = status(repo.path());
    let changed = changed_set(repo.path(), Baseline::Head, None);
    let rendered = diff(
        repo.path(),
        Path::new("clean.txt"),
        Baseline::Head,
        None,
        false,
    );

    assert!(
        !marker.exists(),
        "inherited GIT_CONFIG must not blind the filter inventory or execute repo filters"
    );
    assert_eq!(
        st.get(Path::new("clean.txt")),
        Some(&Status::Modified),
        "hardened status must still report the modified file: {st:?}"
    );
    assert_eq!(
        changed.get(Path::new("clean.txt")),
        Some(&Status::Modified),
        "hardened changed_set must still report the modified file: {changed:?}"
    );
    assert!(
        rendered.contains("+clean-b"),
        "hardened diff must still render the edit: {rendered}"
    );
}
