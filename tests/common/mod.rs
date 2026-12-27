//! Shared test helpers. Dependency-free on purpose: the techstack pins only `insta`
//! and `expectrl` as dev-deps, so we roll a tiny temp-dir + git runner over `std`
//! rather than pull in `tempfile`.

#![allow(dead_code)] // not every integration test uses every helper

use file_viewer::controller::{
    Clipboard, ContentProvider, EditorHandoff, EditorOutcome, GitService, RenderResult,
};
use file_viewer::git::{Baseline, Status};
use file_viewer::presenter::PreviewProjection;
use file_viewer::root::Resolved;
use file_viewer::text_layout::{MarkedLines, WrapIndex};
use file_viewer::view_policy::ViewMode;
use ratatui::text::Text;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, SystemTime};

static COUNTER: AtomicU64 = AtomicU64::new(0);
static SWEEP: Once = Once::new();

/// Prefix every [`TempDir`] path shares, so the leak sweep can recognize its own orphans.
const TEMP_PREFIX: &str = "herdr-fv-test-";

/// Best-effort removal of `herdr-fv-test-*` dirs in `base` whose mtime predates `cutoff`.
///
/// Split out of [`sweep_stale_once`] with an injectable `base` + `cutoff` so it is testable
/// without backdating a directory's mtime. Every step is best-effort: an unreadable base, a
/// racing sweeper from a concurrent run, or a dir that vanishes mid-loop is simply skipped.
pub fn sweep_stale_in(base: &Path, cutoff: SystemTime) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(TEMP_PREFIX) {
            continue;
        }
        // Only sweep dirs old enough that no live run (including a concurrent one) could own
        // them; a dir whose mtime we can't read is left alone rather than risk a live removal.
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|mtime| mtime < cutoff)
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// One-time, best-effort sweep of temp dirs leaked by previous, *killed* test runs.
///
/// [`TempDir`] removes itself on `Drop`, but `Drop` never runs when a test process is killed
/// (a timeout, `SIGKILL`, Ctrl-C, `panic = "abort"`): those orphans then pile up in the system
/// temp dir and can exhaust a small `/tmp` tmpfs. Reclaim them once per process, at first
/// `TempDir::new()`, taking only entries older than an hour so no live run's dirs are touched.
fn sweep_stale_once() {
    SWEEP.call_once(|| {
        if let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(3600)) {
            sweep_stale_in(&std::env::temp_dir(), cutoff);
        }
    });
}

/// A unique temporary directory removed on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new() -> Self {
        sweep_stale_once();
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "{TEMP_PREFIX}{}-{}-{}",
            std::process::id(),
            nanos,
            n
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        TempDir { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Assert that a preview carries the wrapped rows of exactly what it draws at `width` columns: its
/// text, and the lines its line-select marks.
pub fn assert_rows_are_current(preview: &PreviewProjection, width: u16, context: &str) {
    let marked = preview
        .line_select
        .as_ref()
        .filter(|select| !select.passive)
        .map(|select| MarkedLines {
            marker: select.marker,
            start: select.start,
            end: select.end,
        });
    let fresh = WrapIndex::new(&preview.content.lines, width, marked);
    let carried = preview.wrap_index.as_deref();
    assert_eq!(carried, Some(&fresh), "{context}");
}

/// A Clipboard stub that records every copied string instead of touching a real clipboard,
/// so a test can assert what the `y`/`Y` keys would have copied. The `copied` log is shared
/// (`Arc<Mutex<_>>`) so the test keeps a handle to read back after handing the stub to the
/// controller.
#[derive(Default, Clone)]
pub struct RecordingClipboard {
    pub copied: Arc<Mutex<Vec<String>>>,
}

impl Clipboard for RecordingClipboard {
    fn copy(&mut self, text: &str) -> std::io::Result<()> {
        self.copied.lock().unwrap().push(text.to_string());
        Ok(())
    }
}

/// Build a [`Resolved`] for tests: `repo_root` mirrors `root` when it is a git repo (the tests
/// never exercise a *linked* worktree, so `is_worktree` is false and there is no separate
/// top-level). This is the value `Controller::new` now consumes (ADR-0004), and the factory
/// reads it to build the root-bound providers.
pub fn resolved(root: PathBuf, is_git_repo: bool) -> Resolved {
    Resolved {
        repo_root: is_git_repo.then(|| root.clone()),
        root,
        is_git_repo,
        is_worktree: false,
        base_branch: None,
    }
}

/// Run a read/setup `git` command in `dir`, asserting success; returns trimmed stdout.
/// Scrubs repo-redirecting env vars (`GIT_DIR`, `GIT_WORK_TREE`, …, `GIT_CONFIG`) so fixture
/// commands always target the temp repo, never a developer's external repo or config file.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_CONFIG")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("failed to run git");
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `git init` a repo with a deterministic identity and an initial commit.
pub fn init_repo_with_commit(dir: &Path) {
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test"]);
    std::fs::write(dir.join("seed.txt"), "seed\n").expect("write seed");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

/// Canonicalize a path for symlink-stable comparisons (e.g. /tmp on macOS).
pub fn canon(p: &Path) -> PathBuf {
    let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    // On Windows, `fs::canonicalize` returns an extended-length `\\?\` *verbatim* path, whose
    // `Prefix` (VerbatimDisk) does NOT compare equal to the ordinary `Disk` prefix on the
    // non-canonicalized paths the tree builds from a raw root — so `node.path.starts_with(canon)`
    // (and `== canon`) would spuriously fail. Strip the `\\?\` prefix so canon'd paths line up with
    // the tree's. No-op on unix and on already-non-verbatim paths.
    #[cfg(windows)]
    if let Some(rest) = c.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        return PathBuf::from(rest);
    }
    c
}

/// A `Command` that runs the built viewer binary with its cwd set to `dir`. The e2e tests
/// wrap this in an `expectrl` pty session; callers add env (e.g. `EDITOR`) before spawning.
pub fn viewer_command(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_file-viewer"));
    cmd.current_dir(dir);
    // Tests must never reach the network: disable the once-a-day update check in every spawned
    // viewer (it would otherwise run `git ls-remote` against the real repo).
    cmd.env("FILE_VIEWER_NO_UPDATE_CHECK", "1");
    // Scrub ambient host env vars so e2e tests are hermetic whether cargo test runs inside herdr,
    // inside Rex, or in a standalone shell. Individual tests re-add the host vars they want.
    for var in [
        "HERDR_ENV",
        "HERDR_PANE_ID",
        "HERDR_PLUGIN_CONTEXT_JSON",
        "HERDR_BIN_PATH",
        "HERDR_PLUGIN_CONFIG_DIR",
        "REX_SESSION",
        "REX_BLOCK",
        "REX_BIN",
        "FILE_VIEWER_ROOT",
        "HERDR_FILE_VIEWER_ROOT",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

/// A viewer command for an e2e fixture that deliberately supplies fresh cached remote notices.
///
/// This is opt-in: it removes only [`file_viewer::update::DISABLE_ENV`] (and legacy
/// [`file_viewer::update::LEGACY_DISABLE_ENV`]) from [`viewer_command`], leaving
/// every other suite environment setting intact. The caller must set an isolated cache directory
/// with a current successful-check timestamp, so cache freshness, never a network request, suppresses
/// refresh.
pub fn viewer_command_with_notices(dir: &Path) -> Command {
    let mut cmd = viewer_command(dir);
    cmd.env_remove(file_viewer::update::DISABLE_ENV)
        .env_remove(file_viewer::update::LEGACY_DISABLE_ENV);
    cmd
}

/// A `GitService` stub returning empty results, for controllers whose test never exercises git.
pub struct NoopGit;

impl GitService for NoopGit {
    fn status(&self) -> BTreeMap<PathBuf, Status> {
        BTreeMap::new()
    }

    fn changed_set(&self, _baseline: Baseline) -> BTreeMap<PathBuf, Status> {
        BTreeMap::new()
    }

    fn diff(&self, _path: &Path, _baseline: Baseline, _full_context: bool) -> String {
        String::new()
    }

    fn diff_directory(&self, _path: &Path, _baseline: Baseline) -> String {
        String::new()
    }
}

/// A `ContentProvider` stub rendering a fixed placeholder for tests that never read the pane.
pub struct NoopContent;

impl ContentProvider for NoopContent {
    fn render(&self, _path: &Path, _mode: ViewMode, _diff: Option<&str>) -> RenderResult {
        RenderResult {
            content: Text::raw("content"),
            notices: Vec::new(),
            source: None,
        }
    }
}

/// An `EditorHandoff` stub that never takes over the terminal.
pub struct NoopEditor;

impl EditorHandoff for NoopEditor {
    fn open(&mut self, _file: &Path) -> EditorOutcome {
        EditorOutcome::NoTakeover
    }
}

/// A byte-level fingerprint of a workspace (every non-`.git` file) plus its git state, so a test
/// can prove an operation was display-only by comparing before and after.
#[derive(Debug, PartialEq, Eq)]
pub struct WorkspaceFingerprint {
    pub bytes: BTreeMap<PathBuf, Vec<u8>>,
    pub head: String,
    pub porcelain: String,
    pub worktrees: String,
}

pub fn workspace_fingerprint(root: &Path) -> WorkspaceFingerprint {
    fn collect(root: &Path, dir: &Path, bytes: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).expect("read workspace").flatten() {
            let path = entry.path();
            if path.file_name().is_some_and(|name| name == ".git") {
                continue;
            }
            let metadata = entry.metadata().expect("workspace metadata");
            if metadata.is_dir() {
                collect(root, &path, bytes);
            } else if metadata.is_file() {
                bytes.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    std::fs::read(path).expect("read workspace file"),
                );
            }
        }
    }

    let mut bytes = BTreeMap::new();
    collect(root, root, &mut bytes);
    WorkspaceFingerprint {
        bytes,
        head: git(root, &["rev-parse", "HEAD"]),
        porcelain: git(root, &["status", "--porcelain=v1"]),
        worktrees: git(root, &["worktree", "list", "--porcelain"]),
    }
}

/// A running process's cwd: `/proc` on Linux, `lsof` (always present on macOS) elsewhere.
#[cfg(unix)]
pub fn process_cwd(pid: u32) -> PathBuf {
    if let Ok(p) = std::fs::read_link(format!("/proc/{pid}/cwd")) {
        return p;
    }
    let out = Command::new("lsof")
        .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
        .output()
        .expect("run lsof");
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix('n'))
        .unwrap_or_else(|| panic!("no cwd in lsof output: {text}"));
    PathBuf::from(line)
}
