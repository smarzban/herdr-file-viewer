//! Git Service: baseline resolution, changed-set, diff (AC-9, AC-14, AC-15, AC-16)
//! plus the read-only guarantee across all query methods (AC-N2).

mod common;

use common::{TempDir, git};
use herdr_file_viewer::git::{
    Baseline, Status, changed_set, commands_built, default_baseline, diff, diff_directory,
    diff_directory_unless, diff_unless, status,
};
use herdr_file_viewer::root::Resolved;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn make_repo() -> TempDir {
    let repo = TempDir::new();
    git(repo.path(), &["init", "-q", "-b", "main"]);
    git(repo.path(), &["config", "user.email", "t@example.com"]);
    git(repo.path(), &["config", "user.name", "T"]);
    fs::write(repo.path().join("seed.txt"), "1\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "init"]);
    repo
}

fn resolved(repo: &Path) -> Resolved {
    Resolved {
        root: repo.to_path_buf(),
        is_git_repo: true,
        repo_root: Some(repo.to_path_buf()),
        is_worktree: false,
        base_branch: None,
    }
}

#[test]
fn default_branch_uses_head_baseline_and_uncommitted_changed_set() {
    let repo = make_repo();
    fs::write(repo.path().join("seed.txt"), "2\n").unwrap(); // uncommitted edit

    assert_eq!(default_baseline(&resolved(repo.path())), Baseline::Head); // AC-15

    let set = changed_set(repo.path(), Baseline::Head, None);
    assert_eq!(set.get(&PathBuf::from("seed.txt")), Some(&Status::Modified));
}

#[test]
fn feature_branch_uses_base_baseline_including_committed_and_uncommitted_work() {
    let repo = make_repo();
    git(repo.path(), &["checkout", "-q", "-b", "feature"]);
    fs::write(repo.path().join("feat.txt"), "new\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "feature work"]);
    // An uncommitted edit on top of the committed work.
    fs::write(repo.path().join("seed.txt"), "1\nuncommitted\n").unwrap();

    assert_eq!(default_baseline(&resolved(repo.path())), Baseline::Base); // AC-14

    let base_set = changed_set(repo.path(), Baseline::Base, None);
    assert!(
        base_set.contains_key(&PathBuf::from("feat.txt")),
        "committed feature work must appear in the base changed-set"
    );
    assert!(
        base_set.contains_key(&PathBuf::from("seed.txt")),
        "uncommitted tracked changes must also appear against the base baseline"
    );
    // The committed file is clean vs HEAD, so toggling baseline changes the set (AC-16).
    let head_set = changed_set(repo.path(), Baseline::Head, None);
    assert!(
        !head_set.contains_key(&PathBuf::from("feat.txt")),
        "committed file is clean vs HEAD"
    );
}

#[test]
fn diff_returns_unified_text_and_varies_with_baseline() {
    let repo = make_repo();
    git(repo.path(), &["checkout", "-q", "-b", "feature"]);
    fs::write(repo.path().join("seed.txt"), "1\n2\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "extend seed"]);

    let base_diff = diff(
        repo.path(),
        Path::new("seed.txt"),
        Baseline::Base,
        None,
        false,
    );
    assert!(
        base_diff.contains("@@"),
        "base diff is a unified diff (AC-9)"
    );
    assert!(
        base_diff.contains("+2"),
        "base diff shows the committed addition"
    );

    // No uncommitted change → empty HEAD diff; the two baselines differ (AC-16).
    let head_diff = diff(
        repo.path(),
        Path::new("seed.txt"),
        Baseline::Head,
        None,
        false,
    );
    assert!(
        !head_diff.contains("@@"),
        "HEAD diff is empty (no uncommitted change)"
    );
    assert_ne!(base_diff, head_diff);
}

#[test]
fn full_context_diff_includes_whole_file_context_the_compact_diff_omits() {
    // PR2 / AC-9: full_context=true asks git for whole-file context, so lines far from the
    // change (outside the default 3-line hunk window) are present — the compact diff omits them.
    let repo = make_repo();
    let mut lines: Vec<String> = Vec::new();
    lines.push("TOP_MARKER".into());
    for n in 1..=20 {
        lines.push(format!("body{n}"));
    }
    lines.push("BOTTOM_MARKER".into());
    let write = |ls: &[String]| {
        fs::write(repo.path().join("big.txt"), format!("{}\n", ls.join("\n"))).unwrap()
    };
    write(&lines);
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "add big"]);
    // Change one middle line; the markers are far from it (> 3 lines away).
    lines[10] = "CHANGED".into();
    write(&lines);

    let compact = diff(
        repo.path(),
        Path::new("big.txt"),
        Baseline::Head,
        None,
        false,
    );
    let full = diff(
        repo.path(),
        Path::new("big.txt"),
        Baseline::Head,
        None,
        true,
    );

    assert!(
        compact.contains("CHANGED") && full.contains("CHANGED"),
        "both show the change"
    );
    assert!(
        !compact.contains("TOP_MARKER") && !compact.contains("BOTTOM_MARKER"),
        "the compact (3-line) hunk omits distant context:\n{compact}"
    );
    assert!(
        full.contains("TOP_MARKER") && full.contains("BOTTOM_MARKER"),
        "the full-context diff carries the whole file as context:\n{full}"
    );
}

#[test]
fn base_branch_hint_drives_base_queries_for_non_main_master_repos() {
    // A repo whose base branch is "trunk" (no main/master), exactly the case the
    // herdr-supplied hint exists for (AC-14).
    let repo = TempDir::new();
    git(repo.path(), &["init", "-q", "-b", "trunk"]);
    git(repo.path(), &["config", "user.email", "t@example.com"]);
    git(repo.path(), &["config", "user.name", "T"]);
    fs::write(repo.path().join("seed.txt"), "1\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "init"]);
    git(repo.path(), &["checkout", "-q", "-b", "feature"]);
    fs::write(repo.path().join("feat.txt"), "x\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "feature"]);

    let mut r = resolved(repo.path());
    r.base_branch = Some("trunk".to_string());
    assert_eq!(default_baseline(&r), Baseline::Base);

    // With the hint, committed feature work is in the base set...
    let hinted = changed_set(repo.path(), Baseline::Base, Some("trunk"));
    assert!(hinted.contains_key(&PathBuf::from("feat.txt")));
    assert!(
        diff(
            repo.path(),
            Path::new("feat.txt"),
            Baseline::Base,
            Some("trunk"),
            false
        )
        .contains("@@")
    );

    // ...without it (and with no main/master fallback), the Base query degrades to a
    // HEAD comparison, where the committed file is clean — proving the hint is honored.
    let unhinted = changed_set(repo.path(), Baseline::Base, None);
    assert!(!unhinted.contains_key(&PathBuf::from("feat.txt")));
}

#[test]
fn untracked_file_diff_shows_added_content() {
    // AC-9: an untracked (hence "changed") file must show a diff, not an empty pane.
    let repo = make_repo();
    fs::write(repo.path().join("brand_new.txt"), "hello\nworld\n").unwrap();

    let d = diff(
        repo.path(),
        Path::new("brand_new.txt"),
        Baseline::Head,
        None,
        false,
    );
    assert!(
        d.contains("+hello"),
        "untracked file diff shows its content as added"
    );
    assert!(d.contains("+world"));
}

#[test]
fn directory_diff_includes_untracked_descendants() {
    let repo = make_repo();
    let dir = repo.path().join("demo");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("one.txt"), "one\n").unwrap();
    fs::write(dir.join("two.txt"), "two\n").unwrap();

    let d = diff_directory(repo.path(), Path::new("demo"), Baseline::Head, None);
    assert!(d.contains("one.txt"), "first untracked child missing: {d}");
    assert!(d.contains("+one"), "first untracked content missing: {d}");
    assert!(d.contains("two.txt"), "second untracked child missing: {d}");
    assert!(d.contains("+two"), "second untracked content missing: {d}");
}

#[test]
fn directory_diff_scopes_tracked_changes_to_the_pathspec() {
    // The tracked side of a directory diff must be pathspec-scoped: a modified tracked file
    // INSIDE the directory appears; one OUTSIDE it does not. (The untracked path is covered
    // separately above; this guards the `git diff <baseline> -- <dir>` branch.)
    let repo = make_repo();
    fs::create_dir_all(repo.path().join("sub")).unwrap();
    fs::write(repo.path().join("sub/inside.txt"), "orig\n").unwrap();
    fs::write(repo.path().join("outside.txt"), "orig\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "add tracked"]);
    // Modify both tracked files; only the in-scope one may show in a `sub`-scoped diff.
    fs::write(repo.path().join("sub/inside.txt"), "changed\n").unwrap();
    fs::write(repo.path().join("outside.txt"), "changed\n").unwrap();

    let d = diff_directory(repo.path(), Path::new("sub"), Baseline::Head, None);
    assert!(
        d.contains("sub/inside.txt"),
        "in-scope tracked change missing: {d}"
    );
    assert!(
        d.contains("+changed"),
        "in-scope tracked diff content missing: {d}"
    );
    assert!(
        !d.contains("outside.txt"),
        "out-of-scope tracked change must be excluded: {d}"
    );
}

#[test]
fn directory_diff_bounds_untracked_accumulation() {
    // Many large untracked files must not build an unbounded string: the accumulation is capped
    // near the same MAX_DIFF_BYTES (4 MiB) bound `capture_diff` applies to a single git call.
    let repo = make_repo();
    let dir = repo.path().join("big");
    fs::create_dir_all(&dir).unwrap();
    let one_mib = "x\n".repeat(512 * 1024); // exactly 1 MiB of text
    // 8 MiB of untracked content — well past the 4 MiB cap, so an uncapped result would be ~8 MiB.
    for i in 0..8 {
        fs::write(dir.join(format!("f{i:02}.txt")), &one_mib).unwrap();
    }

    let d = diff_directory(repo.path(), Path::new("big"), Baseline::Head, None);
    assert!(
        d.len() <= 4 * 1024 * 1024,
        "output must be bounded to the hard 4 MiB cap, got {} bytes",
        d.len()
    );
    assert!(
        d.len() >= 3 * 1024 * 1024,
        "the cap must still admit a substantial (~4 MiB) prefix, got {} bytes",
        d.len()
    );
}

#[test]
fn a_directory_diff_nobody_wants_any_more_starts_no_further_git() {
    // Every new file costs its own git processes, so a folder of them holds the render worker for
    // seconds unless it stops when the selection moves on.
    let repo = make_repo();
    let dir = repo.path().join("new");
    fs::create_dir_all(&dir).unwrap();
    for i in 0..30 {
        fs::write(dir.join(format!("f{i:02}.txt")), "x\n").unwrap();
    }
    let run = |superseded: &dyn Fn() -> bool| {
        let before = commands_built();
        let diff = diff_directory_unless(
            repo.path(),
            Path::new("new"),
            Baseline::Head,
            None,
            superseded,
        );
        (diff, commands_built() - before)
    };

    let (whole, all_commands) = run(&|| false);
    assert_eq!(whole.unwrap().matches("+x").count(), 30);

    // Give up part-way through the files, counted in git commands so nothing depends on timing.
    let stop_at = commands_built() + all_commands / 2;
    let (abandoned, commands) = run(&|| commands_built() >= stop_at);
    assert_eq!(abandoned, None, "a partial diff is never returned as whole");
    // One more is built when the answer goes stale during a filter inventory: the query itself, which
    // is then not started.
    assert!(
        commands <= all_commands / 2 + 1,
        "it must stop where it is: {commands} of {all_commands} commands"
    );
    assert_eq!(
        run(&|| true),
        (None, 0),
        "nothing starts for an old question"
    );
}

/// However far it has got, a diff that is given up on starts no further git and returns nothing: a
/// lookup cut short looks like one that found nothing, and would lead to a diff against the wrong
/// commit.
#[test]
fn a_diff_can_be_given_up_on_at_every_step() {
    let repo = make_repo();
    git(repo.path(), &["checkout", "-q", "-b", "feature"]);
    fs::write(repo.path().join("seed.txt"), "2\n").unwrap();
    fs::write(repo.path().join("new.txt"), "new\n").unwrap();
    type Query = fn(&Path, &dyn Fn() -> bool) -> Option<String>;
    let queries: [(&str, Query); 3] = [
        ("tracked file", |repo, superseded| {
            let path = Path::new("seed.txt");
            diff_unless(repo, path, Baseline::Base, None, false, superseded)
        }),
        ("new file", |repo, superseded| {
            let path = Path::new("new.txt");
            diff_unless(repo, path, Baseline::Base, None, false, superseded)
        }),
        ("folder", |repo, superseded| {
            diff_directory_unless(repo, Path::new(""), Baseline::Base, None, superseded)
        }),
    ];
    for (name, query) in queries {
        let start = commands_built();
        let whole = query(repo.path(), &|| false).expect("nobody gave up");
        assert!(whole.contains("\n+"), "{name}: {whole}");
        let all_commands = commands_built() - start;
        for step in 0..=all_commands {
            let start = commands_built();
            let answer = query(repo.path(), &|| commands_built() >= start + step);
            let commands = commands_built() - start;
            assert_eq!(answer, None, "{name}: given up on after {step} commands");
            assert!(commands <= step + 1, "{name}: {commands} after {step}");
        }
    }
}

/// Make a file's time an hour old without changing what is in it.
fn set_old_time(repo: &Path, file: &str) {
    let an_hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let handle = fs::File::options()
        .append(true)
        .open(repo.join(file))
        .unwrap();
    handle.set_modified(an_hour_ago).unwrap();
}

/// A git that is already running is stopped as well, whichever step of a folder's diff it is. Each
/// repository here makes git hang at one of them, on a named pipe nobody writes to.
#[cfg(unix)]
#[test]
fn a_git_that_hangs_is_stopped_once_its_answer_is_no_longer_wanted() {
    for (step, pipe, commands_before) in [
        // Read to compare a changed file.
        ("the changes", ".git/info/attributes", 2),
        // Read to list what is in a folder.
        ("the list of new files", "folder/.gitignore", 4),
        // Read to compare a new file, once the index says that no tracked one has changed.
        ("a new file", ".git/info/attributes", 6),
    ] {
        let repo = make_repo();
        fs::create_dir_all(repo.path().join("folder")).unwrap();
        fs::write(repo.path().join("folder/new.txt"), "new\n").unwrap();
        if step == "the changes" {
            fs::write(repo.path().join("seed.txt"), "2\n").unwrap();
        } else {
            // Right after a commit, git reads a file as young as the index to be sure of it.
            set_old_time(repo.path(), "seed.txt");
            git(repo.path(), &["add", "seed.txt"]);
        }
        let pipe = repo.path().join(pipe);
        let _ = fs::remove_file(&pipe);
        fs::create_dir_all(pipe.parent().unwrap()).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());

        // On its own thread, so that a git that is not stopped fails the test and does not hang it.
        let (tx, rx) = std::sync::mpsc::channel();
        let root = repo.path().to_path_buf();
        std::thread::spawn(move || {
            // Each query is a filter inventory and the query itself. Only the one that hangs is given
            // up on, after it has had time to start: one that is merely slow is waited for.
            let hanging = commands_built() + commands_before + 2;
            let asked = std::cell::Cell::new(0);
            let answer = diff_directory_unless(&root, Path::new(""), Baseline::Head, None, &|| {
                asked.set(asked.get() + usize::from(commands_built() >= hanging));
                asked.get() >= 30
            });
            let _ = tx.send((answer, commands_built() == hanging));
        });
        let (answer, stopped_there) = rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("{step}: git was not stopped"));
        assert_eq!(answer, None, "{step}: git did not hang");
        assert!(stopped_there, "{step}: another git was started");
    }
}

/// After a diff, git writes the file times it had to look up to the index. A diff that is killed at
/// that moment would leave `index.lock` behind, and the user's next `git add` would fail.
#[test]
fn a_diff_does_not_touch_the_index() {
    let repo = make_repo();
    fs::write(repo.path().join("other.txt"), "1\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "second"]);
    fs::write(repo.path().join("other.txt"), "2\n").unwrap();
    // Same content, other time: what a formatter or a build leaves behind.
    set_old_time(repo.path(), "seed.txt");
    let index = || fs::read(repo.path().join(".git/index")).unwrap();
    let before = index();

    for baseline in [Baseline::Head, Baseline::Base] {
        let whole = diff_directory(repo.path(), Path::new(""), baseline, None);
        assert!(whole.contains("+2\n"), "{whole}");
        assert!(!whole.contains("seed.txt"), "{whole}");
        for path in ["seed.txt", "other.txt"] {
            diff(repo.path(), Path::new(path), baseline, None, false);
        }
    }
    assert_eq!(index(), before, "a diff only reads");

    // The list of changed files still leaves out a file of which only the time has changed.
    let changed = changed_set(repo.path(), Baseline::Base, None);
    assert_eq!(changed.keys().collect::<Vec<_>>(), [Path::new("other.txt")]);
}

/// A folder's new files are found by its name, not by what git would make of the name as a pattern.
#[cfg(unix)]
#[test]
fn directory_diff_shows_the_new_files_of_a_folder_named_like_a_pattern() {
    let repo = make_repo();
    for name in [":new", ":(top)y", "[id]", "*"] {
        fs::create_dir_all(repo.path().join(name)).unwrap();
        fs::write(repo.path().join(name).join("f.txt"), format!("in {name}\n")).unwrap();
        let shown = diff_directory(repo.path(), Path::new(name), Baseline::Head, None);
        assert!(shown.contains(&format!("+in {name}\n")), "{name}: {shown}");
        assert_eq!(shown.matches("+in ").count(), 1, "{name}: {shown}");
    }
}

#[test]
fn directory_diff_leaves_out_new_files_elsewhere() {
    let repo = make_repo();
    for dir in ["sub", "sub2", "other"] {
        fs::create_dir_all(repo.path().join(dir)).unwrap();
        fs::write(repo.path().join(dir).join("new.txt"), format!("in {dir}\n")).unwrap();
    }
    let scoped = diff_directory(repo.path(), Path::new("sub"), Baseline::Head, None);
    assert!(scoped.contains("+in sub\n"), "{scoped}");
    assert_eq!(scoped.matches("+in ").count(), 1, "{scoped}");
    let whole = diff_directory(repo.path(), Path::new(""), Baseline::Head, None);
    assert_eq!(whole.matches("+in ").count(), 3, "{whole}");
}

#[test]
fn base_queries_on_non_repo_degrade_to_empty() {
    let dir = TempDir::new();
    fs::write(dir.path().join("loose.txt"), "x\n").unwrap();
    assert!(changed_set(dir.path(), Baseline::Base, None).is_empty()); // AC-26
    assert!(changed_set(dir.path(), Baseline::Head, None).is_empty());
}

#[test]
fn remote_tracking_base_branch_is_used_when_no_local_base_exists() {
    // A cloned/worktree repo whose base exists only as origin/main, no local main.
    let repo = make_repo(); // on "main" with seed committed
    let main_sha = git(repo.path(), &["rev-parse", "HEAD"]);
    git(repo.path(), &["checkout", "-q", "-b", "feature"]);
    fs::write(repo.path().join("feat.txt"), "x\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "feature"]);
    git(
        repo.path(),
        &["update-ref", "refs/remotes/origin/main", &main_sha],
    );
    git(repo.path(), &["branch", "-D", "main"]); // base now only remote-tracking

    assert_eq!(default_baseline(&resolved(repo.path())), Baseline::Base); // AC-14
    let set = changed_set(repo.path(), Baseline::Base, None);
    assert!(set.contains_key(&PathBuf::from("feat.txt")));
}

#[test]
fn option_like_base_branch_hint_is_rejected_not_injected() {
    let repo = make_repo(); // local "main" exists as fallback
    git(repo.path(), &["checkout", "-q", "-b", "feature"]);
    fs::write(repo.path().join("feat.txt"), "x\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "feature"]);

    // A hint shaped like a git flag must be ignored (no option injection); resolution
    // falls back to the local base, so committed work is still found.
    let set = changed_set(repo.path(), Baseline::Base, Some("--output=/tmp/pwned"));
    assert!(set.contains_key(&PathBuf::from("feat.txt")));
}

#[test]
fn detached_worktree_defaults_to_base() {
    // A managed worktree checked out in detached HEAD still reviews its body of work vs
    // the base (AC-14), even though there is no current branch name.
    let main = make_repo(); // on "main"
    let wt = main.path().join("wt");
    git(
        main.path(),
        &[
            "worktree",
            "add",
            "-q",
            wt.to_str().unwrap(),
            "-b",
            "feature",
        ],
    );
    git(&wt, &["checkout", "-q", "--detach"]); // detached HEAD inside the worktree

    let mut r = resolved(&wt);
    r.is_worktree = true;
    r.base_branch = Some("main".to_string());
    assert_eq!(default_baseline(&r), Baseline::Base);
}

#[test]
fn non_ascii_filename_round_trips_through_status_and_diff() {
    let repo = make_repo();
    fs::write(repo.path().join("résumé.txt"), "café\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "add"]);
    fs::write(repo.path().join("résumé.txt"), "café\nnoël\n").unwrap();

    let set = changed_set(repo.path(), Baseline::Head, None);
    assert_eq!(
        set.get(&PathBuf::from("résumé.txt")),
        Some(&Status::Modified)
    );
    let d = diff(
        repo.path(),
        Path::new("résumé.txt"),
        Baseline::Head,
        None,
        false,
    );
    assert!(d.contains("+noël"), "diff of a non-ASCII path is not empty");
}

#[test]
fn staged_file_in_unborn_repo_diffs_as_added() {
    // No commits yet → HEAD doesn't resolve; a staged file must still diff as added.
    let repo = TempDir::new();
    git(repo.path(), &["init", "-q", "-b", "main"]);
    git(repo.path(), &["config", "user.email", "t@example.com"]);
    git(repo.path(), &["config", "user.name", "T"]);
    fs::write(repo.path().join("first.txt"), "hello\n").unwrap();
    git(repo.path(), &["add", "first.txt"]);

    let d = diff(
        repo.path(),
        Path::new("first.txt"),
        Baseline::Head,
        None,
        false,
    );
    assert!(
        d.contains("+hello"),
        "unborn-repo staged file shows an added diff (AC-9)"
    );
}

#[test]
fn diff_refuses_paths_outside_the_root() {
    // No arbitrary file reads; the viewer never resolves above its root (AC-N5).
    let repo = make_repo();
    assert!(
        diff(
            repo.path(),
            Path::new("/etc/hostname"),
            Baseline::Head,
            None,
            false
        )
        .is_empty()
    );
    assert!(
        diff(
            repo.path(),
            Path::new("../../etc/hostname"),
            Baseline::Head,
            None,
            false
        )
        .is_empty()
    );
}

// The malicious payload is a `#!/bin/sh` script made executable via unix permission bits; the
// hardening it exercises (core.fsmonitor/core.hooksPath/textconv neutralization) is
// platform-agnostic and already covered by `git_command_applies_every_untrusted_repo_guard` in
// `src/git.rs`, which runs on every platform.
#[cfg(unix)]
#[test]
fn malicious_repo_config_is_not_executed_during_queries() {
    // A planted .git/config must not run programs via fsmonitor/textconv when the viewer
    // opens an untrusted repo.
    let repo = make_repo();
    let marker = repo.path().join("PWNED");
    let script = repo.path().join("payload.sh");
    fs::write(
        &script,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let s = script.to_str().unwrap();
    git(repo.path(), &["config", "core.fsmonitor", s]);
    // Cover every attribute/config-driven exec vector: textconv, ext-diff, clean/smudge.
    fs::write(
        repo.path().join(".gitattributes"),
        "* diff=pwn filter=pwn\n",
    )
    .unwrap();
    git(repo.path(), &["config", "diff.pwn.textconv", s]);
    git(repo.path(), &["config", "filter.pwn.clean", s]);
    git(repo.path(), &["config", "filter.pwn.smudge", s]);
    fs::write(repo.path().join("seed.txt"), "changed\n").unwrap();

    let _ = status(repo.path());
    let _ = changed_set(repo.path(), Baseline::Head, None);
    let _ = diff(
        repo.path(),
        Path::new("seed.txt"),
        Baseline::Head,
        None,
        false,
    );

    assert!(
        !marker.exists(),
        "repo-configured fsmonitor/textconv/clean/smudge must not execute"
    );
}

fn make_submodule_source() -> TempDir {
    let sub = TempDir::new();
    git(sub.path(), &["init", "-q", "-b", "main"]);
    git(sub.path(), &["config", "user.email", "t@example.com"]);
    git(sub.path(), &["config", "user.name", "T"]);
    fs::write(sub.path().join("file.txt"), "hello\n").unwrap();
    git(sub.path(), &["add", "."]);
    git(sub.path(), &["commit", "-q", "-m", "init"]);
    sub
}

fn add_submodule(super_repo: &Path, source: &Path, name: &str) {
    git(
        super_repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            source.to_str().unwrap(),
            name,
        ],
    );
    git(super_repo, &["commit", "-q", "-m", &format!("add {name}")]);
}

/// Force Git past its stat-cache shortcut after a same-byte-length edit so content hashing
/// (and therefore clean filters) would deterministically run if the worktree were inspected.
#[cfg(unix)]
fn rewrite_with_distinct_mtime(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    let touched = Command::new("touch")
        .args(["-t", "200001010000.00"])
        .arg(path)
        .status()
        .expect("run touch");
    assert!(touched.success(), "force fixture mtime");
}

/// `--no-ext-diff` is a flag of the top-level git process. A superproject
/// `diff.submodule=diff` makes Git spawn another diff inside the submodule, and that
/// child would otherwise run the submodule's `diff.external`.
#[cfg(unix)]
#[test]
fn submodule_diff_external_is_not_executed() {
    let sub = make_submodule_source();
    let super_repo = make_repo();
    add_submodule(super_repo.path(), sub.path(), "sub");
    git(super_repo.path(), &["config", "diff.submodule", "diff"]);

    let checkout = super_repo.path().join("sub");
    git(&checkout, &["config", "user.email", "t@example.com"]);
    git(&checkout, &["config", "user.name", "T"]);
    let old_sha = git(&checkout, &["rev-parse", "HEAD"]);

    // Commit a real file change inside the submodule so the old and new submodule trees differ:
    // without `diff.submodule=short`, Git would spawn a nested diff on `file.txt` and invoke
    // `diff.external`.
    fs::write(checkout.join("file.txt"), "hello\ncommitted\n").unwrap();
    git(&checkout, &["add", "file.txt"]);
    git(&checkout, &["commit", "-q", "-m", "move"]);
    let new_sha = git(&checkout, &["rev-parse", "HEAD"]);
    assert_ne!(old_sha, new_sha);

    let tools = TempDir::new();
    let marker = tools.path().join("PWNED");
    let script = tools.path().join("payload.sh");
    fs::write(
        &script,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(
        &checkout,
        &["config", "diff.external", script.to_str().unwrap()],
    );

    let rendered = diff_directory(super_repo.path(), Path::new(""), Baseline::Head, None);
    assert!(
        !marker.exists(),
        "submodule diff.external must not run while rendering a directory diff"
    );
    assert!(
        rendered.contains("Subproject commit"),
        "a changed submodule commit is still reported: {rendered}"
    );
    assert!(
        rendered.contains(&old_sha) && rendered.contains(&new_sha),
        "gitlink diff must report old ({old_sha}) and new ({new_sha}) commits: {rendered}"
    );
}

/// A clean filter that exists only in a populated submodule runs when Git hashes that
/// worktree. `$GIT_DIR/info/attributes` still selects it under `--attr-source`, and
/// `submodule.<name>.ignore=none` defeats a config-only ignore. Status and diff must
/// not enter the worktree.
#[cfg(unix)]
#[test]
fn submodule_only_clean_filter_is_not_executed() {
    let sub = make_submodule_source();
    let super_repo = make_repo();
    add_submodule(super_repo.path(), sub.path(), "sub");
    git(super_repo.path(), &["config", "diff.submodule", "diff"]);
    git(
        super_repo.path(),
        &["config", "diff.ignoreSubmodules", "none"],
    );
    git(
        super_repo.path(),
        &["config", "submodule.sub.ignore", "none"],
    );

    let tools = TempDir::new();
    let marker = tools.path().join("PWNED");
    let script = tools.path().join("payload.sh");
    fs::write(
        &script,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let checkout = super_repo.path().join("sub");
    git(
        &checkout,
        &["config", "filter.evil.clean", script.to_str().unwrap()],
    );
    git(&checkout, &["config", "filter.evil.required", "false"]);
    let git_dir = git(&checkout, &["rev-parse", "--absolute-git-dir"]);
    let info = PathBuf::from(git_dir).join("info");
    fs::create_dir_all(&info).unwrap();
    fs::write(info.join("attributes"), "* filter=evil\n").unwrap();
    // Same length as `hello\n` with a distinct mtime, so a stat check cannot skip hashing.
    rewrite_with_distinct_mtime(&checkout.join("file.txt"), "world\n");
    // Also edit a tracked superproject file so we prove the queries actually ran (not refused).
    fs::write(super_repo.path().join("seed.txt"), "edited\n").unwrap();

    let statuses = status(super_repo.path());
    let changed = changed_set(super_repo.path(), Baseline::Head, None);
    let rendered = diff_directory(super_repo.path(), Path::new(""), Baseline::Head, None);
    assert!(
        !marker.exists(),
        "a submodule-only clean filter must not run during status or a directory diff"
    );
    assert_eq!(
        statuses.get(Path::new("seed.txt")),
        Some(&Status::Modified),
        "superproject status must still run: {statuses:?}"
    );
    assert_eq!(
        changed.get(Path::new("seed.txt")),
        Some(&Status::Modified),
        "superproject changed_set must still run: {changed:?}"
    );
    assert!(
        rendered.contains("+edited"),
        "superproject directory diff must still run: {rendered}"
    );
    assert!(
        !statuses.contains_key(Path::new("sub")) && !changed.contains_key(Path::new("sub")),
        "content-only submodule edits are omitted: statuses={statuses:?}, changed={changed:?}"
    );
    assert!(
        !rendered.contains("-dirty"),
        "no dirty submodule summary should be rendered: {rendered}"
    );
}

#[test]
fn submodule_policy_skips_worktree_edits_and_reports_commit_changes() {
    let sub = make_submodule_source();
    let super_repo = make_repo();
    add_submodule(super_repo.path(), sub.path(), "sub");
    git(super_repo.path(), &["checkout", "-q", "-b", "feature"]);
    // Configure both `.gitmodules` and local git config to demand dirty scanning; the CLI flag
    // must still win.
    git(
        super_repo.path(),
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.sub.ignore",
            "none",
        ],
    );
    git(super_repo.path(), &["add", ".gitmodules"]);
    git(
        super_repo.path(),
        &["commit", "-q", "-m", "set gitmodules ignore=none"],
    );
    git(
        super_repo.path(),
        &["config", "submodule.sub.ignore", "none"],
    );

    let checkout = super_repo.path().join("sub");
    git(&checkout, &["config", "user.email", "t@example.com"]);
    git(&checkout, &["config", "user.name", "T"]);
    let old_sha = git(&checkout, &["rev-parse", "HEAD"]);

    // Modify a tracked file and add an untracked file inside the submodule, alongside tracked and
    // untracked edits in the superproject.
    fs::write(checkout.join("file.txt"), "hello\nmodified\n").unwrap();
    fs::write(checkout.join("untracked_sub.txt"), "new\n").unwrap();
    fs::write(super_repo.path().join("seed.txt"), "super-edit\n").unwrap();
    fs::write(super_repo.path().join("top_new.txt"), "brand-new\n").unwrap();

    let st = status(super_repo.path());
    let head_set = changed_set(super_repo.path(), Baseline::Head, None);
    let base_set = changed_set(super_repo.path(), Baseline::Base, None);
    let dir_diff = diff_directory(super_repo.path(), Path::new(""), Baseline::Head, None);
    let sub_diff = diff(
        super_repo.path(),
        Path::new("sub"),
        Baseline::Head,
        None,
        false,
    );

    assert_eq!(st.get(Path::new("seed.txt")), Some(&Status::Modified));
    assert_eq!(st.get(Path::new("top_new.txt")), Some(&Status::Untracked));
    assert!(
        !st.contains_key(Path::new("sub"))
            && !head_set.contains_key(Path::new("sub"))
            && !base_set.contains_key(Path::new("sub")),
        "modified/untracked files inside a submodule are skipped: st={st:?}, head={head_set:?}, base={base_set:?}"
    );
    assert!(dir_diff.contains("+super-edit"), "{dir_diff}");
    assert!(
        !dir_diff.contains("Subproject commit") && sub_diff.is_empty(),
        "no diff for content-only submodule dirtiness: dir={dir_diff:?}, sub={sub_diff:?}"
    );

    // Move the submodule commit, and even set `submodule.sub.ignore=all`: the CLI policy still
    // reports the moved gitlink commit across status, changed_set, scoped dir diff, and file diff.
    git(&checkout, &["add", "file.txt"]);
    git(&checkout, &["commit", "-q", "-m", "advance sub"]);
    let new_sha = git(&checkout, &["rev-parse", "HEAD"]);
    assert_ne!(old_sha, new_sha);
    git(
        super_repo.path(),
        &["config", "submodule.sub.ignore", "all"],
    );

    let st = status(super_repo.path());
    let head_set = changed_set(super_repo.path(), Baseline::Head, None);
    let base_set = changed_set(super_repo.path(), Baseline::Base, None);
    let scoped_diff = diff_directory(super_repo.path(), Path::new("sub"), Baseline::Head, None);
    let file_diff = diff(
        super_repo.path(),
        Path::new("sub"),
        Baseline::Head,
        None,
        false,
    );

    assert_eq!(st.get(Path::new("sub")), Some(&Status::Modified));
    assert_eq!(head_set.get(Path::new("sub")), Some(&Status::Modified));
    assert_eq!(base_set.get(Path::new("sub")), Some(&Status::Modified));
    for rendered in [&scoped_diff, &file_diff] {
        assert!(
            rendered.contains(&old_sha) && rendered.contains(&new_sha),
            "expected old ({old_sha}) and new ({new_sha}) gitlink commits: {rendered}"
        );
        assert!(
            !rendered.contains("-dirty"),
            "worktree dirtiness inside the moved submodule stays omitted: {rendered}"
        );
    }

    // Staging the gitlink update keeps reporting it against HEAD.
    git(super_repo.path(), &["add", "sub"]);
    let staged_st = status(super_repo.path());
    let staged_diff = diff_directory(super_repo.path(), Path::new("sub"), Baseline::Head, None);
    assert_eq!(staged_st.get(Path::new("sub")), Some(&Status::Modified));
    assert!(
        staged_diff.contains(&old_sha) && staged_diff.contains(&new_sha),
        "staged gitlink update must still render commit diff: {staged_diff}"
    );
}

#[test]
fn unpopulated_and_nested_submodules_keep_superproject_git_features() {
    let inner = make_submodule_source();
    let outer = make_submodule_source();
    add_submodule(outer.path(), inner.path(), "inner");

    let super_repo = make_repo();
    add_submodule(super_repo.path(), outer.path(), "outer");
    git(
        super_repo.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--recursive",
            "-q",
        ],
    );
    // Dirty the nested submodule worktree and add an untracked file there.
    let nested = super_repo.path().join("outer").join("inner");
    fs::write(nested.join("file.txt"), "nested-dirty\n").unwrap();
    fs::write(nested.join("nested_untracked.txt"), "x\n").unwrap();
    fs::write(super_repo.path().join("seed.txt"), "top-edit\n").unwrap();

    let st = status(super_repo.path());
    let rendered = diff_directory(super_repo.path(), Path::new(""), Baseline::Head, None);
    assert_eq!(st.get(Path::new("seed.txt")), Some(&Status::Modified));
    assert!(
        !st.contains_key(Path::new("outer")),
        "nested dirty submodule worktree is skipped: {st:?}"
    );
    assert!(rendered.contains("+top-edit") && !rendered.contains("-dirty"));

    // Unpopulated (deinited) submodule keeps superproject git features working.
    git(
        super_repo.path(),
        &["submodule", "deinit", "-q", "-f", "outer"],
    );
    let st_unpop = status(super_repo.path());
    let rendered_unpop = diff_directory(super_repo.path(), Path::new(""), Baseline::Head, None);
    assert_eq!(st_unpop.get(Path::new("seed.txt")), Some(&Status::Modified));
    assert!(rendered_unpop.contains("+top-edit"));
}

fn remove_loose_object(repo: &Path, oid: &str) {
    let obj = repo
        .join(".git")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&obj, fs::Permissions::from_mode(0o644)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(&obj).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(&obj, perms).unwrap();
    }
    fs::remove_file(&obj).unwrap();
}

/// A hostile repository with a promisor remote and missing objects makes unhardened `git diff`
/// and `git status` spawn a lazy fetch, executing `remote.<name>.uploadpack`, `core.sshCommand`,
/// or `ext::` helpers. `GIT_NO_LAZY_FETCH=1` and an empty `GIT_ALLOW_PROTOCOL` must block every
/// transport across `status`, `changed_set`, `diff`, and `diff_directory`.
#[cfg(unix)]
#[test]
fn promisor_lazy_fetch_is_not_executed() {
    use std::os::unix::fs::PermissionsExt;

    let repo = make_repo();
    fs::write(repo.path().join("target.txt"), "hello\n").unwrap();
    git(repo.path(), &["add", "target.txt"]);
    git(repo.path(), &["commit", "-q", "-m", "add target"]);

    let blob_oid = git(repo.path(), &["rev-parse", "HEAD:target.txt"]);
    let tree_oid = git(repo.path(), &["rev-parse", "HEAD^{tree}"]);
    remove_loose_object(repo.path(), &blob_oid);
    fs::write(repo.path().join("target.txt"), "changed\n").unwrap();

    let tools = TempDir::new();
    let marker = tools.path().join("LAZY_PWNED");
    let shell_quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let script_body = format!(
        "#!/bin/sh\ntouch {}\nexit 1\n",
        shell_quote(marker.to_str().unwrap())
    );
    let script = tools.path().join("payload.sh");
    fs::write(&script, &script_body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    // `ext::` splits its command string on whitespace without shell quoting, so keep its helper
    // at a space-free relative path inside `.git/` (not a worktree file) to survive spaced TMPDIR.
    let ext_script = repo.path().join(".git").join("ext-payload.sh");
    fs::write(&ext_script, &script_body).unwrap();
    fs::set_permissions(&ext_script, fs::Permissions::from_mode(0o755)).unwrap();

    git(
        repo.path(),
        &["config", "core.repositoryformatversion", "1"],
    );
    git(
        repo.path(),
        &["config", "extensions.partialclone", "origin"],
    );
    git(repo.path(), &["config", "remote.origin.promisor", "true"]);
    let fake_remote = tools.path().join("fake-remote");
    let quoted_script = shell_quote(script.to_str().unwrap());

    let clean_git = |dir: &Path| {
        let mut cmd = Command::new("git");
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_CONFIG")
            .arg("-C")
            .arg(dir);
        cmd
    };

    let vectors: [(&str, Vec<(&str, &str)>); 3] = [
        (
            "uploadpack",
            vec![
                ("remote.origin.url", fake_remote.to_str().unwrap()),
                ("remote.origin.uploadpack", quoted_script.as_str()),
            ],
        ),
        (
            "ext::",
            vec![
                ("remote.origin.url", "ext::./.git/ext-payload.sh"),
                ("protocol.ext.allow", "always"),
            ],
        ),
        (
            "sshCommand",
            vec![
                ("remote.origin.url", "ssh://example.invalid/repo.git"),
                ("core.sshCommand", quoted_script.as_str()),
            ],
        ),
    ];

    for (name, settings) in &vectors {
        for key in [
            "remote.origin.url",
            "remote.origin.uploadpack",
            "protocol.ext.allow",
            "core.sshCommand",
        ] {
            let _ = clean_git(repo.path())
                .args(["config", "--unset-all", key])
                .output();
        }
        for (k, v) in settings {
            git(repo.path(), &["config", k, v]);
        }
        // Precondition: unhardened git really invokes the payload on this Git build, so the
        // negative assertion below cannot pass vacuously.
        let _ = clean_git(repo.path())
            .env_remove("GIT_NO_LAZY_FETCH")
            .env_remove("GIT_ALLOW_PROTOCOL")
            .env_remove("GIT_SSH_COMMAND")
            .env_remove("GIT_SSH")
            .args(["diff", "--no-ext-diff", "--no-textconv"])
            .output()
            .expect("run unhardened git diff");
        assert!(
            marker.exists(),
            "precondition failed: unhardened git diff did not invoke {name} lazy fetch"
        );
        fs::remove_file(&marker).unwrap();

        let st = status(repo.path());
        let changed = changed_set(repo.path(), Baseline::Head, None);
        let file_diff = diff(
            repo.path(),
            Path::new("target.txt"),
            Baseline::Head,
            None,
            false,
        );
        let dir_diff = diff_directory(repo.path(), Path::new(""), Baseline::Head, None);
        assert!(
            !marker.exists(),
            "hardened git queries must not invoke {name} via promisor lazy fetch"
        );
        // `status` / `changed_set` compare the index and working tree without opening the missing
        // HEAD blob, while `diff` / `diff_directory` need the missing blob and degrade to empty.
        assert_eq!(
            st.get(Path::new("target.txt")),
            Some(&Status::Modified),
            "status must still mark target.txt modified for {name}: {st:?}"
        );
        assert_eq!(
            changed.get(Path::new("target.txt")),
            Some(&Status::Modified),
            "changed_set must still mark target.txt modified for {name}: {changed:?}"
        );
        assert!(
            file_diff.is_empty(),
            "missing-blob file diff must degrade to empty for {name}, got: {file_diff:?}"
        );
        assert!(
            dir_diff.is_empty(),
            "missing-blob directory diff must degrade to empty for {name}, got: {dir_diff:?}"
        );
    }

    // Also drop HEAD's tree so `git status` itself encounters a missing promisor object.
    for key in ["protocol.ext.allow", "core.sshCommand"] {
        let _ = clean_git(repo.path())
            .args(["config", "--unset-all", key])
            .output();
    }
    git(
        repo.path(),
        &["config", "remote.origin.url", fake_remote.to_str().unwrap()],
    );
    git(
        repo.path(),
        &["config", "remote.origin.uploadpack", &quoted_script],
    );
    remove_loose_object(repo.path(), &tree_oid);
    let _ = clean_git(repo.path())
        .env_remove("GIT_NO_LAZY_FETCH")
        .env_remove("GIT_ALLOW_PROTOCOL")
        .env_remove("GIT_SSH_COMMAND")
        .env_remove("GIT_SSH")
        .args(["status", "--porcelain=v1", "-z", "-uall"])
        .output()
        .expect("run unhardened git status");
    assert!(
        marker.exists(),
        "precondition failed: unhardened git status did not invoke lazy fetch for missing tree"
    );
    fs::remove_file(&marker).unwrap();

    let st = status(repo.path());
    let changed = changed_set(repo.path(), Baseline::Head, None);
    let dir_diff = diff_directory(repo.path(), Path::new(""), Baseline::Head, None);
    assert!(
        !marker.exists(),
        "hardened status/diff must not invoke lazy fetch when HEAD's tree is missing"
    );
    assert!(
        st.is_empty(),
        "missing HEAD tree status must degrade to empty: {st:?}"
    );
    assert!(
        changed.is_empty(),
        "missing HEAD tree changed_set must degrade to empty: {changed:?}"
    );
    assert!(
        dir_diff.is_empty(),
        "missing HEAD tree directory diff must degrade to empty: {dir_diff:?}"
    );
}

/// Disabling lazy fetches must not break ordinary read-only queries in a partial clone when the
/// inspected file's own objects are already present locally.
#[test]
fn partial_clone_with_local_objects_keeps_working() {
    let repo = make_repo();
    fs::write(repo.path().join("untouched.txt"), "stay\n").unwrap();
    fs::write(repo.path().join("touched.txt"), "v1\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "add pair"]);

    let untouched_blob = git(repo.path(), &["rev-parse", "HEAD:untouched.txt"]);
    remove_loose_object(repo.path(), &untouched_blob);

    git(
        repo.path(),
        &["config", "core.repositoryformatversion", "1"],
    );
    git(
        repo.path(),
        &["config", "extensions.partialclone", "origin"],
    );
    git(repo.path(), &["config", "remote.origin.promisor", "true"]);
    git(
        repo.path(),
        &[
            "config",
            "remote.origin.url",
            "https://example.invalid/r.git",
        ],
    );

    fs::write(repo.path().join("touched.txt"), "v2\n").unwrap();

    let st = status(repo.path());
    let changed = changed_set(repo.path(), Baseline::Head, None);
    let rendered = diff(
        repo.path(),
        Path::new("touched.txt"),
        Baseline::Head,
        None,
        false,
    );
    assert_eq!(st.get(Path::new("touched.txt")), Some(&Status::Modified));
    assert_eq!(
        changed.get(Path::new("touched.txt")),
        Some(&Status::Modified)
    );
    assert!(
        rendered.contains("+v2"),
        "locally available diff in a partial clone must still render: {rendered}"
    );
}

/// `git diff --no-index -- /dev/null -` interprets `-` as stdin, so without `.stdin(Stdio::null())`
/// in `capture_stdout` diffing an untracked file named `-` blocks forever on an open terminal/pipe.
/// Re-exec this test in a child with a held-open stdin pipe so removing `Stdio::null()` stalls past
/// the deadline and fails the test.
#[test]
fn untracked_dash_file_diff_does_not_hang_on_open_stdin() {
    const CHILD_REPO_ENV: &str = "HFV_TEST_DASH_DIFF_REPO";
    if let Ok(repo_path) = std::env::var(CHILD_REPO_ENV) {
        let _ = diff(
            Path::new(&repo_path),
            Path::new("-"),
            Baseline::Head,
            None,
            false,
        );
        return;
    }

    let repo = make_repo();
    fs::write(repo.path().join("-"), "dash file\n").unwrap();

    let exe = std::env::current_exe().expect("locate test binary");
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "untracked_dash_file_diff_does_not_hang_on_open_stdin",
        ])
        .env(CHILD_REPO_ENV, repo.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn dash-file diff child");
    // Keep the write end of stdin open for the entire wait so an un-nulled git child blocks.
    let _stdin_keepalive = child.stdin.take();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let status = status.expect(
        "diffing an untracked `-` file blocked on open stdin (capture_stdout must null stdin)",
    );
    assert!(status.success(), "child test exited with {status}");
}

// Creating a symlink reliably without elevated privilege is a unix assumption (Windows
// symlink creation needs Developer Mode or admin rights, not guaranteed on a CI runner); the
// escape-via-symlink guard itself (`is_within_root`'s canonicalize check) is platform-agnostic.
#[cfg(unix)]
#[test]
fn diff_refuses_symlink_escaping_the_root() {
    // A symlinked intermediate directory must not let a path resolve outside the root.
    let repo = make_repo();
    let outside = TempDir::new();
    fs::write(outside.path().join("secret.txt"), "TOPSECRET\n").unwrap();
    std::os::unix::fs::symlink(outside.path(), repo.path().join("escape")).unwrap();

    let d = diff(
        repo.path(),
        Path::new("escape/secret.txt"),
        Baseline::Head,
        None,
        false,
    );
    assert!(
        d.is_empty(),
        "must not read files via a symlink escaping the root (AC-N5)"
    );
    assert!(!d.contains("TOPSECRET"));
}

#[test]
fn baseline_queries_do_not_mutate_the_repo() {
    let repo = make_repo();
    git(repo.path(), &["checkout", "-q", "-b", "feature"]);
    fs::write(repo.path().join("feat.txt"), "x\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "w"]);
    fs::write(repo.path().join("seed.txt"), "z\n").unwrap();

    let before = git(repo.path(), &["status", "--porcelain"]);
    let head_before = git(repo.path(), &["rev-parse", "HEAD"]);

    let _ = default_baseline(&resolved(repo.path()));
    let _ = changed_set(repo.path(), Baseline::Base, None);
    let _ = changed_set(repo.path(), Baseline::Head, None);
    let _ = diff(
        repo.path(),
        Path::new("seed.txt"),
        Baseline::Base,
        None,
        false,
    );
    let _ = diff(
        repo.path(),
        Path::new("feat.txt"),
        Baseline::Head,
        None,
        false,
    );

    assert_eq!(
        before,
        git(repo.path(), &["status", "--porcelain"]),
        "AC-N2"
    );
    assert_eq!(
        head_before,
        git(repo.path(), &["rev-parse", "HEAD"]),
        "AC-N2"
    );
}

/// `head_state` reads the branch and HEAD's commit in one `rev-parse` (the focus-gain diff check
/// and the tree's branch title share it): both `None` on an unborn HEAD, both set on a branch, and
/// the commit alone (no branch) on a detached HEAD.
#[test]
fn head_state_reports_branch_and_head_commit() {
    let dir = TempDir::new();
    let repo = dir.path();
    // Its own repo from the start, so a git repo around the temp dir cannot answer instead.
    git(repo, &["init", "-q"]);
    assert_eq!(
        herdr_file_viewer::git::head_state(repo),
        (None, None),
        "unborn HEAD"
    );
    git(repo, &["config", "user.email", "test@example.com"]);
    git(repo, &["config", "user.name", "Test"]);
    fs::write(repo.join("seed.txt"), "seed\n").unwrap();
    git(repo, &["add", "."]);
    git(repo, &["commit", "-q", "-m", "init"]);
    git(repo, &["checkout", "-q", "-b", "feature"]);
    let oid = git(repo, &["rev-parse", "HEAD"]);
    assert_eq!(
        herdr_file_viewer::git::head_state(repo),
        (Some("feature".to_string()), Some(oid.clone()))
    );
    git(repo, &["checkout", "-q", "--detach"]);
    assert_eq!(herdr_file_viewer::git::head_state(repo), (None, Some(oid)));
}

/// A repo where the untracked `app/[id]/page.tsx` sits beside a tracked, modified `app/i/page.tsx`.
/// Read as a git pattern, the first name matches the second, and `app/[id]` the file `app/d`.
fn bracket_repo() -> TempDir {
    let repo = make_repo();
    fs::create_dir_all(repo.path().join("app/i")).unwrap();
    fs::create_dir_all(repo.path().join("app/[id]")).unwrap();
    fs::write(repo.path().join("app/i/page.tsx"), "plain\n").unwrap();
    fs::write(repo.path().join("app/d"), "plain\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "plain route"]);
    fs::write(repo.path().join("app/i/page.tsx"), "plain edited\n").unwrap();
    fs::write(repo.path().join("app/d"), "plain edited\n").unwrap();
    fs::write(repo.path().join("app/[id]/page.tsx"), "bracket\n").unwrap();
    repo
}

#[test]
fn a_file_name_with_pattern_characters_shows_its_own_diff() {
    let repo = bracket_repo();
    for baseline in [Baseline::Head, Baseline::Base] {
        let bracket = diff(
            repo.path(),
            Path::new("app/[id]/page.tsx"),
            baseline,
            None,
            false,
        );
        assert!(bracket.contains("+bracket"), "{baseline:?}: {bracket}");
        assert!(!bracket.contains("plain"), "{baseline:?}: {bracket}");

        let plain = diff(
            repo.path(),
            Path::new("app/i/page.tsx"),
            baseline,
            None,
            false,
        );
        assert!(plain.contains("+plain edited"), "{baseline:?}: {plain}");
        assert!(!plain.contains("bracket"), "{baseline:?}: {plain}");
    }
}

#[test]
fn a_directory_name_with_pattern_characters_scopes_its_own_diff() {
    let repo = bracket_repo();
    let bracket = diff_directory(repo.path(), Path::new("app/[id]"), Baseline::Head, None);
    assert!(bracket.contains("+bracket"), "{bracket}");
    assert!(!bracket.contains("plain"), "{bracket}");

    let plain = diff_directory(repo.path(), Path::new("app/i"), Baseline::Head, None);
    assert!(plain.contains("+plain edited"), "{plain}");
    assert!(!plain.contains("bracket"), "{plain}");
}

#[test]
#[cfg(unix)] // `*` is not legal in Windows file names
fn a_folder_named_like_a_pattern_diffs_only_itself() {
    let repo = make_repo();
    for dir in ["*", "other"] {
        fs::create_dir(repo.path().join(dir)).unwrap();
        fs::write(repo.path().join(dir).join("tracked.txt"), "one\n").unwrap();
    }
    git(repo.path(), &["add", "-A", "."]);
    git(repo.path(), &["commit", "-q", "-m", "odd folder"]);
    for dir in ["*", "other"] {
        fs::write(
            repo.path().join(dir).join("tracked.txt"),
            format!("edit in {dir}\n"),
        )
        .unwrap();
        fs::write(
            repo.path().join(dir).join("new.txt"),
            format!("new in {dir}\n"),
        )
        .unwrap();
    }

    let star = diff_directory(repo.path(), Path::new("*"), Baseline::Head, None);
    assert!(star.contains("+edit in *"), "{star}");
    assert!(star.contains("+new in *"), "{star}");
    assert!(!star.contains("in other"), "{star}");
}

#[test]
#[cfg(unix)] // `:` and `*` are not legal in Windows file names
fn magic_and_glob_characters_in_a_tracked_name_are_literal() {
    let repo = make_repo();
    for name in [":note.txt", "a*.txt", "ab.txt"] {
        fs::write(repo.path().join(name), "one\n").unwrap();
    }
    git(repo.path(), &["add", "-A", "."]);
    git(repo.path(), &["commit", "-q", "-m", "odd names"]);
    for name in [":note.txt", "a*.txt", "ab.txt"] {
        fs::write(repo.path().join(name), format!("two {name}\n")).unwrap();
    }

    let colon = diff(
        repo.path(),
        Path::new(":note.txt"),
        Baseline::Head,
        None,
        false,
    );
    assert!(colon.contains("+two :note.txt"), "{colon}");
    // Looked up without its colon it would count as untracked and show as a new file.
    assert!(colon.contains("-one"), "{colon}");
    let star = diff(
        repo.path(),
        Path::new("a*.txt"),
        Baseline::Head,
        None,
        false,
    );
    assert!(star.contains("+two a*.txt"), "{star}");
    assert!(!star.contains("ab.txt"), "{star}");
}

/// Git refuses to combine some of its pathspec modes, so one inherited from the launching shell must
/// not reach a query. Re-runs the tests above in a child process that has each one set.
#[test]
fn inherited_pathspec_settings_do_not_change_or_break_a_query() {
    let settings = [
        ("GIT_GLOB_PATHSPECS", "1"),
        ("GIT_NOGLOB_PATHSPECS", "1"),
        ("GIT_ICASE_PATHSPECS", "1"),
        ("GIT_LITERAL_PATHSPECS", "0"),
    ];
    for (var, value) in settings {
        let mut child = Command::new(std::env::current_exe().unwrap());
        for (inherited, _) in settings {
            child.env_remove(inherited); // one from this shell would break the fixture's own git
        }
        let out = child
            .args(["with_pattern_characters", "--test-threads=2"])
            .env(var, value)
            .output()
            .expect("re-run the pathspec tests");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("2 passed"), "{var}={value}: {stdout}");
    }
}
