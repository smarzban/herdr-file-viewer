//! Git Service — read-only answers to git questions (status, baseline, changed-set, diff).
//!
//! Issues **only** read-only `git` subcommands (AC-N2), capturing stdout via
//! `std::process`. Not-a-repo or any git failure degrades to an empty/neutral result so
//! the viewer keeps working as a plain browser (AC-26).
//!
//! The viewer opens *untrusted* repositories (e.g. an agent's worktree, a clone), so
//! every invocation is hardened against repo-controlled code execution: executable filters
//! are neutralized, `--no-ext-diff` + `--no-textconv` refuse diff/textconv programs,
//! `diff.submodule=short` stops Git from spawning a nested diff that would not inherit
//! those flags, `--ignore-submodules=dirty` keeps status and diff from hashing a
//! populated submodule's worktree, `core.fsmonitor` and `core.hooksPath` are neutralized,
//! `GIT_NO_LAZY_FETCH=1` + an empty `GIT_ALLOW_PROTOCOL` + `GIT_TERMINAL_PROMPT=0` refuse
//! promisor lazy fetches, remote transports, and terminal prompts, repo-redirecting env
//! including `GIT_CONFIG` is scrubbed, and `GIT_OPTIONAL_LOCKS=0` keeps status, and
//! `diff.autoRefreshIndex=false` a patch diff, from writing the index (AC-N2). Paths are parsed
//! from NUL-delimited (`-z`) output as raw bytes, so any filename — spaces, control chars,
//! non-ASCII — maps to the real filesystem path. The host's base-branch hint is threaded
//! through every Base query so the baseline used to *decide* Base matches the one used to
//! *compute* it.

use crate::proc::CaptureError;
use crate::root::Resolved;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// git's well-known empty-tree object — the baseline for an unborn repo's first files.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The host's null-device token: the untracked-file diff base and the `core.hooksPath`
/// neutralization target both need a path that always resolves to "discard" — `/dev/null`
/// on unix, `NUL` on Windows (AC-6).
#[cfg(unix)]
const NULL_DEVICE: &str = "/dev/null";
#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";

/// Unified-context window for a full-context (whole-file) diff: a value far larger than any
/// real file, so every unchanged line is emitted as context around the changes. The output is
/// bounded by [`MAX_DIFF_BYTES`] (and the render layer's AC-13 cap), so an enormous file's
/// diff is never buffered whole.
const FULL_CONTEXT: &str = "-U1000000";

/// Upper bound on bytes captured from a `git diff`, so a full-context diff of a huge file (or
/// an untracked whole-file diff) cannot buffer the entire file into memory before the render
/// layer's display cap (AC-13) runs. Comfortably above that display cap (render's ~1 MB), so
/// it never reduces what the user sees — only the transient buffer and git's work.
const MAX_DIFF_BYTES: u64 = 4 * 1024 * 1024; // 4 MB
/// Hard cap on how many untracked descendants a directory diff will spawn a `git` process for.
/// The byte cap ([`MAX_DIFF_BYTES`]) alone does not bound process spawns: a directory of many
/// *small* untracked files stays under it while still spawning one process each. The render
/// layer's AC-13 preview cap truncates the visible pane far below this, so a dropped tail is
/// never displayed.
const MAX_UNTRACKED_DIFF_FILES: usize = 512;

/// The working-tree status query. `-uall` lists each untracked file individually (not a collapsed
/// `dir/`); `-z` gives verbatim NUL-delimited paths (no quoting/escaping to misparse).
const STATUS_ARGS: &[&str] = &["status", "--porcelain=v1", "-z", "-uall"];

/// A file's git status against the working tree (AC-7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Modified,
    Added,
    Deleted,
    Untracked,
}

/// What a diff and the meaning of "changed" compare against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Baseline {
    /// Uncommitted changes only (vs HEAD).
    Head,
    /// The full body of work since forking from the base branch.
    Base,
}

/// Per-file working-tree status, keyed by repo-root-relative path.
pub fn status(repo_root: &Path) -> BTreeMap<PathBuf, Status> {
    status_with(&|args| run_bytes(repo_root, args))
}

fn status_with(run: Run) -> BTreeMap<PathBuf, Status> {
    match run(STATUS_ARGS) {
        // Not a repo / git unavailable → empty (AC-26).
        None => BTreeMap::new(),
        Some(out) => parse_porcelain_status(&out),
    }
}

/// Decode one raw path field from git's NUL-delimited (`-z`) output into a [`PathBuf`].
///
/// unix: a lossless byte-for-byte mapping (today's `OsStr::from_bytes`) — any filename
/// (spaces, control chars, non-UTF-8 bytes) maps to the real filesystem path, since unix
/// `OsStr` is an arbitrary byte sequence.
///
/// Windows: git always emits UTF-8 path bytes (Windows paths are UTF-16 internally, so a
/// non-UTF-8 byte sequence from git is essentially unreachable there). Bytes are decoded as
/// UTF-8; a path that somehow fails to decode is dropped (`None`) rather than panicking,
/// consistent with this module's degrade-to-neutral rule (AC-5).
#[cfg(unix)]
fn path_from_git_bytes(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

#[cfg(windows)]
fn path_from_git_bytes(bytes: &[u8]) -> Option<PathBuf> {
    std::str::from_utf8(bytes).ok().map(PathBuf::from)
}

/// Parse `git status --porcelain=v1 -z -uall` output into a per-path status map.
///
/// Extracted from [`status`] so the parser's defensive branches (truncated records,
/// unknown XY codes, rename/copy `old -> new` form, empty input) are unit-testable
/// without a live git repo. Pure: bytes in, map out.
fn parse_porcelain_status(out: &[u8]) -> BTreeMap<PathBuf, Status> {
    let mut map = BTreeMap::new();
    let mut fields = out.split(|&b| b == 0).filter(|f| !f.is_empty());
    while let Some(rec) = fields.next() {
        // Porcelain v1 record: two status chars, a space, then the path.
        if rec.len() < 3 {
            continue;
        }
        let code = std::str::from_utf8(&rec[..2]).unwrap_or("");
        let path = &rec[3..];
        // A rename/copy is followed by a separate NUL field with the original path.
        if code.contains('R') || code.contains('C') {
            fields.next();
        }
        if let Some(s) = classify(code)
            && let Some(p) = path_from_git_bytes(path)
        {
            map.insert(p, s);
        }
    }
    map
}

/// Parse `git diff --name-status -z` output into a per-path status map.
///
/// Extracted from [`changed_set`] so the parser's defensive branches (rename/copy
/// `code, old, new` triples, truncated records, unknown codes, empty input) are
/// unit-testable without a live git repo. Pure: bytes in, map out.
fn parse_name_status(out: &[u8]) -> BTreeMap<PathBuf, Status> {
    let mut map = BTreeMap::new();
    let mut fields = out.split(|&b| b == 0).filter(|f| !f.is_empty());
    while let Some(code_f) = fields.next() {
        let code = std::str::from_utf8(code_f).unwrap_or("");
        // Rename/copy emits code, old, new; everything else code, path.
        let path = if matches!(code.chars().next(), Some('R' | 'C')) {
            fields.next(); // old
            fields.next() // new
        } else {
            fields.next()
        };
        let Some(path) = path else { break };
        if let Some(s) = classify_name_status(code)
            && let Some(p) = path_from_git_bytes(path)
        {
            map.insert(p, s);
        }
    }
    map
}

/// The context-smart default baseline: base branch on a feature branch / worktree
/// (AC-14), else HEAD on the base/default branch (AC-15).
pub fn default_baseline(resolved: &Resolved) -> Baseline {
    let Some(repo) = resolved.repo_root.as_deref() else {
        return Baseline::Head;
    };
    match (
        resolve_base_branch(
            &|args| run_bytes(repo, args),
            resolved.base_branch.as_deref(),
        ),
        current_branch(repo),
    ) {
        // On a branch other than the base/default branch → compare to the base (AC-14).
        (Some(base), Some(cur)) if base != cur => Baseline::Base,
        // A detached managed worktree is still a body of work to review vs the base.
        (Some(_), None) if resolved.is_worktree => Baseline::Base,
        // On the base branch, plain detached HEAD, or no base info → vs HEAD (AC-15).
        _ => Baseline::Head,
    }
}

/// The set of files changed against `baseline`, keyed by repo-root-relative path.
/// `base_hint` is the host-supplied base branch (carried from the launch context); it is
/// used for the Base baseline so the query matches `default_baseline`'s decision.
pub fn changed_set(
    repo_root: &Path,
    baseline: Baseline,
    base_hint: Option<&str>,
) -> BTreeMap<PathBuf, Status> {
    changed_set_from(&status(repo_root), repo_root, baseline, base_hint)
}

/// [`changed_set`] from a [`status`] the caller already has, so one refresh scans the working tree
/// once and its markers and changed-set describe the same moment.
pub fn changed_set_from(
    status: &BTreeMap<PathBuf, Status>,
    repo_root: &Path,
    baseline: Baseline,
    base_hint: Option<&str>,
) -> BTreeMap<PathBuf, Status> {
    let run: Run = &|args| run_bytes(repo_root, args);
    changed_set_with(run, status, baseline, base_hint)
}

/// [`status`] and [`changed_set_from`] it in one go, for a caller that may stop waiting: `None` once
/// `give_up` says so, or git does not list its filters in time.
pub fn refresh_unless(
    repo_root: &Path,
    baseline: Baseline,
    base_hint: Option<&str>,
    give_up: &dyn Fn() -> bool,
) -> Option<(BTreeMap<PathBuf, Status>, BTreeMap<PathBuf, Status>)> {
    // Without an answer to one of the questions the rest looks like a clean repository.
    let unanswered = Cell::new(false);
    let run: Run = &|args| {
        if unanswered.get() {
            return None;
        }
        ask(repo_root, args, give_up).unwrap_or_else(|NoAnswer| {
            unanswered.set(true);
            None
        })
    };
    let status = status_with(run);
    let changed = changed_set_with(run, &status, baseline, base_hint);
    (!unanswered.get()).then_some((status, changed))
}

fn changed_set_with(
    run: Run,
    status: &BTreeMap<PathBuf, Status>,
    baseline: Baseline,
    base_hint: Option<&str>,
) -> BTreeMap<PathBuf, Status> {
    match baseline {
        // Uncommitted changes vs HEAD — exactly the working-tree status.
        Baseline::Head => status.clone(),
        Baseline::Base => {
            // No resolvable base → degrade to a HEAD comparison (consistent with diff()).
            let Some(fork) = base_fork_point(run, base_hint) else {
                return status.clone();
            };
            // `git diff <fork>` compares the fork-point tree to the working tree, so it
            // already includes committed-on-branch AND uncommitted tracked changes.
            let mut map = BTreeMap::new();
            if let Some(out) = run(&[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--name-status",
                "-z",
                &fork,
            ]) {
                map = parse_name_status(&out);
            }
            // Untracked files aren't in `git diff` but are part of the body of work.
            for (path, s) in status {
                if *s == Status::Untracked {
                    map.entry(path.clone()).or_insert(Status::Untracked);
                }
            }
            map
        }
    }
}

/// Raw unified diff text for one file against `baseline` (AC-9). Empty if unavailable.
/// An untracked file (or any file in an unborn repo) is diffed against the empty tree so
/// AC-9 still shows the new file's content rather than an empty pane.
pub fn diff(
    repo_root: &Path,
    path: &Path,
    baseline: Baseline,
    base_hint: Option<&str>,
    full_context: bool,
) -> String {
    diff_unless(repo_root, path, baseline, base_hint, full_context, &|| {
        false
    })
    .unwrap_or_default()
}

/// [`diff`] for a caller that may stop wanting the answer. Once `superseded` says yes, the running
/// git is killed, no further one starts, and the answer is `None`. `superseded` must keep saying yes
/// once it has.
pub fn diff_unless(
    repo_root: &Path,
    path: &Path,
    baseline: Baseline,
    base_hint: Option<&str>,
    full_context: bool,
    superseded: &dyn Fn() -> bool,
) -> Option<String> {
    // Never resolve a path outside the root — no arbitrary file reads, and the viewer
    // does not navigate above its root (AC-N5).
    if !is_within_root(repo_root, path) {
        return Some(String::new());
    }
    // For the full-context (whole-file) diff, ask git for a very large unified-context window
    // so every unchanged line is emitted as context around the changes; the default (3 lines)
    // gives the compact hunks-only diff. The render layer still bounds the result (AC-13).
    let unified = full_context.then_some(FULL_CONTEXT);
    // The path is appended as a raw OsStr arg (not lossy UTF-8) so non-ASCII / non-UTF-8
    // filenames reach git verbatim and their diffs are not silently empty.
    if is_untracked(repo_root, path, superseded)? {
        return diff_untracked(repo_root, path, unified, superseded);
    }
    let against = compared_with(repo_root, baseline, base_hint, superseded)?;
    let mut args = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color"];
    args.extend(unified);
    args.push(&against);
    args.push("--");
    let mut cmd = git_command(repo_root, &args);
    cmd.arg(path);
    capture_diff(cmd, superseded)
}

/// What a diff against `baseline` compares the working tree with. `None` once `superseded`: a lookup
/// that was cut short looks like one that found nothing, so its result must not be used.
fn compared_with(
    repo_root: &Path,
    baseline: Baseline,
    base_hint: Option<&str>,
    superseded: &dyn Fn() -> bool,
) -> Option<String> {
    let run = |args: &[&str]| run_bytes_unless(repo_root, args, superseded);
    let against = match baseline {
        Baseline::Head => head_or_empty_tree(&run),
        Baseline::Base => {
            base_fork_point(&run, base_hint).unwrap_or_else(|| head_or_empty_tree(&run))
        }
    };
    (!superseded()).then_some(against)
}

/// The `/dev/null`-vs-file `--no-index` patch for a KNOWN-untracked path (all its content shown
/// as additions). The caller guarantees `path` is untracked, so this skips the `is_untracked`
/// probe that the general [`diff`] must run first — one `git` process, not two. `unified` is the
/// optional full-context window. Read-only, and the same root-confinement guard [`diff`] applies
/// (AC-N5) so a status-derived path can never resolve outside the tree. `None` once `superseded`
/// says the patch is no longer wanted.
fn diff_untracked(
    repo_root: &Path,
    path: &Path,
    unified: Option<&str>,
    superseded: &dyn Fn() -> bool,
) -> Option<String> {
    if !is_within_root(repo_root, path) {
        return Some(String::new());
    }
    if superseded() {
        return None;
    }
    let mut args = vec![
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-index",
        "--no-color",
    ];
    args.extend(unified);
    args.push("--");
    args.push(NULL_DEVICE);
    let mut cmd = git_command(repo_root, &args);
    cmd.arg(path);
    capture_diff(cmd, superseded)
}

/// Raw unified diff for every change under `rel_dir` against `baseline`.
/// `rel_dir` is repo-root-relative; an empty path means the whole tree root (no pathspec).
/// Tracked changes come from one directory-scoped git diff; untracked files are appended using the
/// same `--no-index` path used by the single-file [`diff`] query, so a status-mode directory view
/// includes every `?` descendant as well as modified/staged/deleted tracked files.
pub fn diff_directory(
    repo_root: &Path,
    rel_dir: &Path,
    baseline: Baseline,
    base_hint: Option<&str>,
) -> String {
    diff_directory_unless(repo_root, rel_dir, baseline, base_hint, &|| false).unwrap_or_default()
}

/// [`diff_directory`] for a caller that may stop wanting the answer, on the terms of [`diff_unless`].
/// A folder of new files costs two git processes each, so a large one takes seconds.
pub fn diff_directory_unless(
    repo_root: &Path,
    rel_dir: &Path,
    baseline: Baseline,
    base_hint: Option<&str>,
    superseded: &dyn Fn() -> bool,
) -> Option<String> {
    // Same root-bound check as [`diff`]: reject absolute paths and any `..` component so a
    // pathspec cannot escape the tree root (AC-N5). Pass the *relative* path — joining first
    // would make `is_within_root` see an absolute path and always reject it.
    if !rel_dir.as_os_str().is_empty() && !is_within_root(repo_root, rel_dir) {
        return Some(String::new());
    }
    let against = compared_with(repo_root, baseline, base_hint, superseded)?;
    let mut cmd = git_command(
        repo_root,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            &against,
            "--",
        ],
    );
    // Pathspec only when scoped to a subdir; empty pathspec = whole tree.
    if !rel_dir.as_os_str().is_empty() {
        cmd.arg(rel_dir);
    }
    let mut output = capture_diff(cmd, superseded)?;

    // `git diff` intentionally omits untracked paths. Append each untracked descendant as a safe
    // /dev/null-vs-file patch via [`diff_untracked`] — NOT the general [`diff`], which would
    // re-spawn `git ls-files` to re-establish untracked-ness we already have from `status` (a
    // second, wasted process per file).
    //
    // Two independent bounds, because they guard different resources:
    //   • BYTES — cap the running total at [`MAX_DIFF_BYTES`] (like [`capture_diff`] does for a
    //     single invocation) so the string can't grow oversized; the final admitted patch is
    //     trimmed to the remaining budget at a UTF-8 boundary.
    //   • COUNT — cap the number of spawned processes at [`MAX_UNTRACKED_DIFF_FILES`]; the byte cap
    //     alone doesn't bound spawns when the untracked files are small (many stay under it).
    // The render layer's AC-13 preview cap truncates the visible pane far below either bound, so a
    // dropped tail is never displayed. `status` is a `BTreeMap`, so the paths admitted before a cap
    // are the lexicographically-first ones (deterministic), not an arbitrary subset.
    let cap = MAX_DIFF_BYTES as usize;
    let mut spawned = 0usize;
    let status = run_bytes_unless(repo_root, STATUS_ARGS, superseded);
    for (path, state) in parse_porcelain_status(&status.unwrap_or_default()) {
        if cap.saturating_sub(output.len()) == 0 || spawned >= MAX_UNTRACKED_DIFF_FILES {
            break;
        }
        if state != Status::Untracked
            || (!rel_dir.as_os_str().is_empty() && !path.starts_with(rel_dir))
        {
            continue;
        }
        spawned += 1;
        let file_diff = diff_untracked(repo_root, &path, None, superseded)?;
        if file_diff.is_empty() {
            continue;
        }
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        // Append only what fits in the remaining budget, cut at a char boundary so the String
        // stays valid UTF-8. `floor_char_boundary` returns the largest boundary <= the index.
        let budget = cap.saturating_sub(output.len());
        let take = file_diff.floor_char_boundary(budget.min(file_diff.len()));
        output.push_str(&file_diff[..take]);
    }
    (!superseded()).then_some(output)
}

/// Cached answer to [`probe_attr_source`]. One probe per process; every later query reuses it.
static ATTR_SOURCE_SUPPORTED: OnceLock<bool> = OnceLock::new();

/// Whether this `git` accepts `--attr-source` (git ≥ 2.40). Apple's Xcode git is still 2.39.x
/// and treats the unknown flag as a hard error, so passing it unconditionally made every query
/// fail and the viewer degraded to a plain, non-git browser (#160).
fn attr_source_supported() -> bool {
    *ATTR_SOURCE_SUPPORTED.get_or_init(probe_attr_source)
}

/// Probe: `git --attr-source=<empty-tree> --version`. Success means the flag is known; any
/// failure (unknown option, git missing) means omit it. `--version` needs no repository.
fn probe_attr_source() -> bool {
    crate::proc::command("git")
        .arg(format!("--attr-source={EMPTY_TREE}"))
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Turn git's NUL-delimited config-key bytes into an OS argument without changing the driver
/// name. Repository config is untrusted, so lossy decoding would leave a non-UTF-8 driver active.
#[cfg(unix)]
fn os_string_from_git_bytes(bytes: Vec<u8>) -> Option<OsString> {
    use std::os::unix::ffi::OsStringExt;
    Some(OsString::from_vec(bytes))
}

#[cfg(windows)]
fn os_string_from_git_bytes(bytes: Vec<u8>) -> Option<OsString> {
    String::from_utf8(bytes).ok().map(OsString::from)
}

/// Extract every configured filter driver name from `git config --null --name-only` output.
/// A driver subsection may itself contain dots, so split at the final dot, not every dot.
fn configured_filter_driver_names(out: &[u8]) -> BTreeSet<Vec<u8>> {
    let mut drivers = BTreeSet::new();
    for key in out.split(|byte| *byte == 0).filter(|key| !key.is_empty()) {
        let Some(prefix) = key.get(..7) else { continue };
        if !prefix.eq_ignore_ascii_case(b"filter.") {
            continue;
        }
        let Some(last_dot) = key.iter().rposition(|byte| *byte == b'.') else {
            continue;
        };
        if last_dot < 7 {
            continue;
        }
        let field = &key[last_dot + 1..];
        if [b"clean".as_slice(), b"smudge", b"process", b"required"]
            .iter()
            .any(|candidate| field.eq_ignore_ascii_case(candidate))
        {
            drivers.insert(key[7..last_dot].to_vec());
        }
    }
    drivers
}

/// How long the filter-name inventory may block. An included config path that never returns
/// (for example a fifo) must not freeze every later git query; past this budget the inventory
/// is unavailable and the caller fails closed.
const FILTER_INVENTORY_TIMEOUT: Duration = Duration::from_secs(2);

/// Largest config-key listing accepted from the inventory. A truncated read is incomplete, so
/// it is refused rather than turned into a partial override list.
const MAX_FILTER_INVENTORY_BYTES: u64 = 1024 * 1024;

/// Read filter driver names without consulting attributes or the index, then return command-line
/// overrides that make every configured filter a non-required no-op. Git's documented behavior for
/// a filter without a command is pass-through; in git 2.39's `convert.c`, empty clean/process
/// strings are likewise rejected by the `*cmd` check before any child can spawn.
fn configured_filter_overrides(repo_root: &Path) -> Result<Vec<OsString>, NoFilters> {
    configured_filter_overrides_within(repo_root, FILTER_INVENTORY_TIMEOUT)
}

/// Why the configured filters are not known. No query runs then.
#[derive(Debug, PartialEq, Eq)]
enum NoFilters {
    /// Git did not list them in time. It may the next time.
    TimedOut,
    /// Git could not list them, or the list cannot be trusted.
    Unusable,
}

fn configured_filter_overrides_within(
    repo_root: &Path,
    timeout: Duration,
) -> Result<Vec<OsString>, NoFilters> {
    // One deadline covers both the child's exit and the reader thread's hand-off.
    let deadline = Instant::now() + timeout;
    let mut child = base_git_command(repo_root)
        .args([
            "config",
            "--includes",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^filter\.",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| NoFilters::Unusable)?;
    let Some(stdout) = child.stdout.take() else {
        let _ = crate::proc::terminate_and_reap(&mut child);
        return Err(NoFilters::Unusable);
    };
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let read = stdout
            .take(MAX_FILTER_INVENTORY_BYTES)
            .read_to_end(&mut buf)
            .ok()
            .map(|_| buf);
        let _ = sender.send(read);
    });
    // Read first, then wait: end of output means the child is exiting, so the wait is short. On
    // overrun the wait kills and reaps the child. Do not parse a partial listing.
    let read = receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    let status = crate::proc::wait_until(&mut child, deadline).ok_or(NoFilters::TimedOut)?;
    let stdout = read
        .map_err(|_| NoFilters::TimedOut)?
        .ok_or(NoFilters::Unusable)?;
    if stdout.len() as u64 >= MAX_FILTER_INVENTORY_BYTES {
        return Err(NoFilters::Unusable);
    }
    // `git config --get-regexp` returns 1 for no matches. Every other failure is unsafe to
    // interpret as "no filters": fail closed rather than running the requested repo query with
    // an incomplete inventory.
    let no_matches = status.code() == Some(1) && stdout.is_empty();
    if !(status.success() || no_matches) {
        return Err(NoFilters::Unusable);
    }

    filter_overrides_from_config(&stdout).ok_or(NoFilters::Unusable)
}

fn filter_overrides_from_config(output: &[u8]) -> Option<Vec<OsString>> {
    configured_filter_driver_names(output)
        .into_iter()
        .flat_map(|driver| {
            ["clean", "smudge", "process", "required"]
                .into_iter()
                .map(move |field| {
                    // Git splits `-c key=value` at the first equals sign.
                    if driver.contains(&b'=') {
                        return None;
                    }
                    let mut arg = b"filter.".to_vec();
                    arg.extend_from_slice(&driver);
                    arg.push(b'.');
                    arg.extend_from_slice(field.as_bytes());
                    arg.push(b'=');
                    if field == "required" {
                        arg.extend_from_slice(b"false");
                    }
                    os_string_from_git_bytes(arg)
                })
        })
        .collect()
}

/// Start a git command with the environment and repository selection shared by the safe config
/// inventory and every viewer query. The inventory runs only the built-in `git config`, which
/// reads configuration but does not read attributes/index content or invoke filter drivers.
fn base_git_command(repo_root: &Path) -> Command {
    COMMANDS_BUILT.set(COMMANDS_BUILT.get() + 1);
    let mut cmd = if repo_root.is_absolute() {
        crate::proc::command("git")
    } else {
        Command::new(crate::proc::resolve_program(std::ffi::OsStr::new("git")))
    };
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        // Refuse promisor lazy fetches and every transport protocol: a hostile partial clone with
        // missing objects must not spawn `uploadpack`, `ssh`, `ext::`, or any remote helper, and
        // a benign partial clone must not mutate `.git/objects/` via a background fetch (AC-N2).
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        // Every path the viewer passes names one file or directory. Git would otherwise read
        // `[`, `*`, `?` and a leading `:` in it as a pattern, and answer for a different file.
        // Git refuses to run with this mode and an inherited glob or icase mode, so those go.
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env_remove("GIT_GLOB_PATHSPECS")
        .env_remove("GIT_NOGLOB_PATHSPECS")
        .env_remove("GIT_ICASE_PATHSPECS")
        // Drop inherited repo-redirecting env so queries resolve against `-C <repo>`, not
        // a GIT_DIR/GIT_WORK_TREE the viewer happened to be launched with, and drop `GIT_CONFIG`
        // so `git config` (the filter inventory) consults the same config sources as
        // `status`/`diff` instead of being redirected away from `.git/config`. Global/system
        // overrides (`GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`) apply uniformly across git
        // subcommands and are intentionally preserved.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_CONFIG")
        .arg("-C")
        .arg(repo_root)
        .args(["-c", "core.fsmonitor=false"])
        .arg("-c")
        .arg(format!("core.hooksPath={NULL_DEVICE}"))
        // `--no-ext-diff` / `--no-textconv` are flags of this process only. A repository
        // `diff.submodule=diff` makes Git spawn another `git diff` inside a populated
        // submodule, and that child does not receive those flags, so the submodule's
        // `diff.external` (and, without `--attr-source`, its textconv) would run.
        // Command-line `-c` overrides the repo value and is inherited by that child, and
        // `short` never spawns the content diff. It does not stop the `git status` Git
        // spawns to decide whether a submodule worktree is dirty; that child is refused
        // by `--ignore-submodules=dirty` on the status and diff argv below.
        .args(["-c", "diff.submodule=short"]);
    cmd
}

thread_local! {
    static COMMANDS_BUILT: Cell<usize> = const { Cell::new(0) };
}

/// How many git commands this thread has built, filter inventories included. Every process costs
/// several milliseconds, and most run on the input thread, so a test pins the number per action.
#[doc(hidden)]
pub fn commands_built() -> usize {
    COMMANDS_BUILT.get()
}

/// Build a `git -C <dir> <args>` command hardened for read-only use against an **untrusted**
/// repository: `GIT_OPTIONAL_LOCKS=0` stops status from writing the index and
/// `diff.autoRefreshIndex=false` a diff that shows a patch (AC-N2);
/// `GIT_NO_LAZY_FETCH=1`, an empty `GIT_ALLOW_PROTOCOL`, and `GIT_TERMINAL_PROMPT=0` block
/// promisor lazy fetches, remote transports, and interactive prompts; `core.fsmonitor` /
/// `core.hooksPath` are neutralized; `diff.submodule=short` keeps a nested repository from
/// running its own external diff; `status` and `diff` pass `--ignore-submodules=dirty` so Git
/// does not hash a submodule worktree (a per-submodule `ignore=none` overrides the config key
/// and does not override that flag); every configured clean/smudge/process filter is replaced by
/// an empty non-required command; and inherited repo-redirecting env (`GIT_DIR`, …,
/// `GIT_CONFIG`) is dropped. **This is the single source of that hardening** for the Git Service
/// and Root Resolver.
///
/// `--attr-source` still pins worktree attributes to the empty tree when available. Older git
/// omits that unsupported flag. Filter overrides also cover attribute sources the flag does not
/// replace, including `$GIT_DIR/info/attributes`.
pub(crate) fn git_command(repo_root: &Path, args: &[&str]) -> Command {
    match timely_git_command(repo_root, args) {
        Ok(command) => command,
        Err(_) => refused_command(repo_root),
    }
}

/// [`git_command`] for a caller that can do without an answer: [`NoAnswer`] when the filters were not
/// listed in time.
fn timely_git_command(repo_root: &Path, args: &[&str]) -> Result<Command, NoAnswer> {
    match configured_filter_overrides(repo_root) {
        Ok(filter_overrides) => Ok(git_command_with(
            repo_root,
            args,
            attr_source_supported(),
            &filter_overrides,
        )),
        Err(NoFilters::TimedOut) => Err(NoAnswer),
        Err(NoFilters::Unusable) => Ok(refused_command(repo_root)),
    }
}

/// A global option that git cannot recognize fails before repository setup or command dispatch. This
/// keeps the degrade-to-neutral behavior without risking a query whose executable-filter inventory
/// could not be established.
fn refused_command(repo_root: &Path) -> Command {
    let mut refused = base_git_command(repo_root);
    refused.arg("--herdr-refuse-unverified-filter-config");
    refused
}

/// Shared builder with explicit feature and filter inputs so unit tests do not depend on the
/// runner's git version or repository configuration.
fn git_command_with(
    repo_root: &Path,
    args: &[&str],
    pin_attr_source: bool,
    filter_overrides: &[OsString],
) -> Command {
    let mut cmd = base_git_command(repo_root);
    if pin_attr_source {
        cmd.arg(format!("--attr-source={EMPTY_TREE}"));
    }
    for filter_override in filter_overrides {
        cmd.arg("-c").arg(filter_override);
    }
    // `--ignore-submodules` is a command flag, not a `-c` value. `submodule.<name>.ignore`
    // overrides `diff.ignoreSubmodules` and would turn a config-only setting back into a
    // descent. Status and diff are the commands that spawn `git status` inside a populated
    // submodule; that child runs a clean filter configured only in the submodule.
    if let Some((subcommand, rest)) = args.split_first() {
        // After a diff, git writes the file times it had to look up to the index, and
        // `GIT_OPTIONAL_LOCKS=0` does not stop it. A diff can be killed at that moment, which would
        // leave `index.lock` behind and make the user's next `git add` fail. The patch is the same
        // without it. `--name-status` is never killed and needs it: it would otherwise list files
        // of which only the time has changed.
        if *subcommand == "diff" && !rest.contains(&"--name-status") {
            cmd.args(["-c", "diff.autoRefreshIndex=false"]);
        }
        cmd.arg(*subcommand);
        if *subcommand == "status" || *subcommand == "diff" {
            cmd.arg("--ignore-submodules=dirty");
        }
        cmd.args(rest);
    }
    cmd
}

/// Capture a git command's stdout (lossy) regardless of exit code, bounded to
/// [`MAX_DIFF_BYTES`]. `git diff` exits 1 under `--no-index` *because* it found differences,
/// so we cannot gate on success. `None` once `superseded` says the output is no longer wanted, with
/// git killed and reaped.
///
/// The read is bounded so a full-context diff (`-U1000000`) of a huge file — or an untracked
/// whole-file diff — cannot buffer the entire file into memory before the render layer's cap
/// (AC-13) runs: we read at most `MAX_DIFF_BYTES`, then kill git (which is otherwise blocked
/// writing to the now-unread pipe). The render layer still truncates the visible diff and
/// shows its notice; this bound is comfortably above that display cap, so it only limits the
/// transient buffer (and git's work), never what the user sees.
fn capture_diff(mut cmd: Command, superseded: &dyn Fn() -> bool) -> Option<String> {
    match crate::proc::capture(&mut cmd, MAX_DIFF_BYTES, superseded) {
        Ok(captured) => Some(String::from_utf8_lossy(&captured.stdout).into_owned()),
        Err(CaptureError::NotStarted) => Some(String::new()),
        Err(CaptureError::GaveUp) => None,
    }
}

/// Run a read-only `git` command, returning raw stdout bytes (for `-z` parsing).
/// `None` if git is missing or exits non-zero (degrade to a plain browser, AC-26).
fn run_bytes(repo_root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = git_command(repo_root, args).output().ok()?;
    out.status.success().then_some(out.stdout)
}

/// [`run_bytes`] for a caller that may stop wanting the answer: `None` as well once `superseded` says
/// so. The caller has to ask again before it reads a `None` as git's own answer.
fn run_bytes_unless(
    repo_root: &Path,
    args: &[&str],
    superseded: &dyn Fn() -> bool,
) -> Option<Vec<u8>> {
    if superseded() {
        return None;
    }
    let captured =
        crate::proc::capture(&mut git_command(repo_root, args), u64::MAX, superseded).ok()?;
    captured.success().then_some(captured.stdout)
}

/// Git was not waited for, so nothing is known about the question. Unlike a git that fails, which is
/// an answer: there is no repository, no commit, no such branch.
struct NoAnswer;

/// [`run_bytes`] for a background refresh. The running git is stopped once `give_up` says so and no
/// further one started. Only the list of changed files is left to finish, because git may be writing
/// the index (see [`git_command_with`]).
fn ask(
    repo_root: &Path,
    args: &[&str],
    give_up: &dyn Fn() -> bool,
) -> Result<Option<Vec<u8>>, NoAnswer> {
    if give_up() {
        return Err(NoAnswer);
    }
    let mut command = timely_git_command(repo_root, args)?;
    if args.first() == Some(&"diff") {
        let out = command.output().ok();
        return Ok(out.filter(|out| out.status.success()).map(|out| out.stdout));
    }
    match crate::proc::capture(&mut command, u64::MAX, give_up) {
        Ok(captured) => Ok(captured.success().then_some(captured.stdout)),
        Err(crate::proc::CaptureError::NotStarted) => Ok(None),
        Err(crate::proc::CaptureError::GaveUp) => Err(NoAnswer),
    }
}

/// Runs one read-only git query: [`run_bytes`], or [`run_bytes_unless`], for one repository.
type Run<'a> = &'a dyn Fn(&[&str]) -> Option<Vec<u8>>;

/// The trimmed text of a query's answer (for branch names / hashes).
fn trimmed(answer: Vec<u8>) -> String {
    String::from_utf8_lossy(&answer).trim().to_string()
}

/// Run a read-only `git` command and trim the stdout (for branch names / hashes).
fn run_trimmed(repo_root: &Path, args: &[&str]) -> Option<String> {
    run_bytes(repo_root, args).map(trimmed)
}

/// The current branch name, or `None` when detached. `pub` so the Session Controller can cache
/// it for the tree's bottom-border title (it is computed once per (re-)root, never per-frame).
pub fn current_branch(repo_root: &Path) -> Option<String> {
    match run_trimmed(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        Some(b) if b != "HEAD" => Some(b),
        _ => None,
    }
}

/// The current branch (as [`current_branch`]) and HEAD's commit id, from ONE `git rev-parse`.
/// Both `None` outside a repo or before the first commit (an unborn HEAD fails the call).
pub fn head_state(repo_root: &Path) -> (Option<String>, Option<String>) {
    run_trimmed(repo_root, HEAD_STATE_ARGS).map_or((None, None), |out| parse_head_state(&out))
}

/// [`head_state`] for a caller that may stop waiting for the answer: `None` once `give_up` says so, or
/// when git does not list its filters in time.
pub(crate) fn head_state_unless(
    repo_root: &Path,
    give_up: &dyn Fn() -> bool,
) -> Option<(Option<String>, Option<String>)> {
    let answer = ask(repo_root, HEAD_STATE_ARGS, give_up).ok()?;
    Some(answer.map_or((None, None), |out| parse_head_state(&trimmed(out))))
}

const HEAD_STATE_ARGS: &[&str] = &["rev-parse", "HEAD", "--abbrev-ref", "HEAD"];

fn parse_head_state(out: &str) -> (Option<String>, Option<String>) {
    let mut lines = out.lines();
    let oid = lines.next().map(str::to_owned);
    let branch = lines.next().filter(|b| *b != "HEAD").map(str::to_owned);
    (branch, oid)
}

/// `HEAD` when it resolves, else git's empty-tree object so an unborn repo's first
/// (staged) files still diff as additions instead of failing on `bad revision 'HEAD'`.
fn head_or_empty_tree(run: Run) -> String {
    if run(&["rev-parse", "--verify", "--quiet", "HEAD"]).is_some() {
        "HEAD".to_string()
    } else {
        EMPTY_TREE.to_string()
    }
}

/// A path that stays within the root: relative, free of parent-dir (`..`) components, and
/// — once resolved — not escaping the root via a symlinked intermediate directory.
fn is_within_root(repo_root: &Path, path: &Path) -> bool {
    if path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return false;
    }
    // If the target resolves (exists), ensure symlinks didn't lead outside the root.
    match (
        repo_root.join(path).canonicalize(),
        repo_root.canonicalize(),
    ) {
        (Ok(full), Ok(root)) => full.starts_with(root),
        // Non-existent target (e.g. a deleted file): the lexical checks already bound it.
        _ => true,
    }
}

/// Whether `path` is untracked (not in the index) but present on disk. The path is passed
/// as a raw OsStr arg so non-UTF-8 names match the index correctly. `None` once `superseded`.
fn is_untracked(repo_root: &Path, path: &Path, superseded: &dyn Fn() -> bool) -> Option<bool> {
    if superseded() {
        return None;
    }
    let mut cmd = git_command(repo_root, &["ls-files", "--error-unmatch", "--"]);
    cmd.arg(path);
    let tracked = match crate::proc::capture(&mut cmd, u64::MAX, superseded) {
        Ok(captured) => captured.success(),
        Err(CaptureError::NotStarted) => false,
        Err(CaptureError::GaveUp) => return None,
    };
    Some(!tracked && repo_root.join(path).exists())
}

/// Whether a ref resolves to a commit. `--end-of-options` keeps a `-`-prefixed name from
/// being parsed as a flag (defense-in-depth alongside [`is_safe_ref`]).
fn ref_exists(run: Run, name: &str) -> bool {
    run(&[
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &format!("{name}^{{commit}}"),
    ])
    .is_some()
}

/// A host-supplied branch name we are willing to pass to git. Rejects empty and
/// option-like (`-`-prefixed) values so an untrusted hint can't inject a git flag.
fn is_safe_ref(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('-')
}

/// The base/default branch: the host's hint if it is safe and resolves, else the
/// conventional fallback. Remote-tracking refs are included so a freshly-cloned repo or
/// worktree whose base exists only as `origin/main` still resolves a base (AC-14).
fn resolve_base_branch(run: Run, hint: Option<&str>) -> Option<String> {
    if let Some(h) = hint
        && is_safe_ref(h)
        && ref_exists(run, h)
    {
        return Some(h.to_string());
    }
    ["main", "master", "origin/main", "origin/master"]
        .into_iter()
        .find(|c| ref_exists(run, c))
        .map(str::to_string)
}

/// The merge-base of the base branch and HEAD — where the body of work forks off.
fn base_fork_point(run: Run, hint: Option<&str>) -> Option<String> {
    let base = resolve_base_branch(run, hint)?;
    run(&["merge-base", &base, "HEAD"]).map(trimmed)
}

/// Map a 2-char porcelain code to one of the four tree statuses (AC-7).
/// Precedence: untracked, then deleted, then added, then any other change → modified.
fn classify(code: &str) -> Option<Status> {
    if code == "??" {
        Some(Status::Untracked)
    } else if code.contains('D') {
        Some(Status::Deleted)
    } else if code.contains('A') {
        Some(Status::Added)
    } else if code.trim().is_empty() {
        None // unmodified / ignored
    } else {
        Some(Status::Modified) // M, R, C, T, …
    }
}

/// Map a `git diff --name-status` code letter to a tree status.
fn classify_name_status(code: &str) -> Option<Status> {
    match code.chars().next() {
        Some('A') => Some(Status::Added),
        Some('D') => Some(Status::Deleted),
        Some('M' | 'T' | 'R' | 'C') => Some(Status::Modified),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_directory_rejects_parent_dir_and_absolute_pathspecs() {
        // AC-N5: pathspecs must stay inside the tree root. `..` and absolute paths are rejected
        // before any git invocation (is_within_root rejects both).
        let root = Path::new("/tmp/some-repo");
        assert_eq!(
            diff_directory(root, Path::new(".."), Baseline::Head, None),
            "",
            "parent-dir pathspec must not run git"
        );
        assert_eq!(
            diff_directory(root, Path::new("../outside"), Baseline::Head, None),
            "",
            "escaped relative pathspec must not run git"
        );
        assert_eq!(
            diff_directory(root, Path::new("/etc"), Baseline::Head, None),
            "",
            "absolute pathspec must not run git"
        );
    }

    // ---- path_from_git_bytes: platform path-decode seam (AC-5, T-1) ------------

    /// unix: a byte sequence with spaces and non-ASCII (but valid UTF-8) bytes maps
    /// losslessly to the equivalent `PathBuf`, matching today's `OsStr::from_bytes` behaviour.
    #[cfg(unix)]
    #[test]
    fn path_from_git_bytes_unix_maps_arbitrary_bytes_losslessly() {
        let bytes = "my résumé file.txt".as_bytes();
        assert_eq!(
            path_from_git_bytes(bytes),
            Some(PathBuf::from("my résumé file.txt"))
        );
    }

    /// unix: even non-UTF-8 bytes (which a real OS filename can legally contain) decode
    /// without loss — `OsStr` is an arbitrary byte sequence on unix.
    #[cfg(unix)]
    #[test]
    fn path_from_git_bytes_unix_preserves_non_utf8_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let bytes = [b'a', 0xFF, b'b'];
        let decoded = path_from_git_bytes(&bytes).expect("non-UTF-8 bytes still decode on unix");
        assert_eq!(decoded.as_os_str().as_bytes(), &bytes);
    }

    /// Windows: git emits UTF-8 path bytes; a UTF-8 byte path decodes to the equivalent
    /// `PathBuf` (the contract this seam exists to satisfy — AC-5).
    #[cfg(windows)]
    #[test]
    fn path_from_git_bytes_windows_decodes_utf8_paths() {
        let bytes = "my résumé file.txt".as_bytes();
        assert_eq!(
            path_from_git_bytes(bytes),
            Some(PathBuf::from("my résumé file.txt"))
        );
    }

    /// Windows: a non-UTF-8 byte sequence (essentially unreachable from real git output)
    /// is dropped (`None`), never a panic — the module's degrade-to-neutral rule.
    #[cfg(windows)]
    #[test]
    fn path_from_git_bytes_windows_drops_invalid_utf8_without_panic() {
        let bytes = [0xFFu8, 0xFE, 0xFD];
        assert_eq!(path_from_git_bytes(&bytes), None);
    }

    // ---- NULL_DEVICE: platform null-device seam (AC-6, T-2) --------------------

    /// unix: the null-device token is `/dev/null`.
    #[cfg(unix)]
    #[test]
    fn null_device_is_dev_null_on_unix() {
        assert_eq!(NULL_DEVICE, "/dev/null");
    }

    /// Windows: the null-device token is `NUL`.
    #[cfg(windows)]
    #[test]
    fn null_device_is_nul_on_windows() {
        assert_eq!(NULL_DEVICE, "NUL");
    }

    /// `git_command`'s `core.hooksPath` hardening uses the same host null-device token as the
    /// untracked-diff base (both derive from [`NULL_DEVICE`]), so the two callers cannot drift.
    #[test]
    fn hooks_path_hardening_uses_the_null_device_constant() {
        let cmd = git_command(Path::new("/some/repo"), &["status"]);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.contains(&format!("core.hooksPath={NULL_DEVICE}")),
            "hooksPath uses the platform null-device constant: {args:?}"
        );
    }

    /// Shared assertions for the base untrusted-repo guards applied to both the filter
    /// inventory (`base_git_command`) and every viewer query (`git_command_with`).
    fn assert_base_guards(cmd: &Command) {
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.iter().any(|a| a == "-C"),
            "runs with -C <dir>: {args:?}"
        );
        assert!(
            args.contains(&"core.fsmonitor=false".to_string()),
            "fsmonitor neutralized: {args:?}"
        );
        assert!(
            args.contains(&format!("core.hooksPath={NULL_DEVICE}")),
            "hooks neutralized: {args:?}"
        );
        assert!(
            args.contains(&"diff.submodule=short".to_string()),
            "submodule content diffs are not spawned: {args:?}"
        );

        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for (var, expected) in [
            ("GIT_OPTIONAL_LOCKS", "0"),
            ("GIT_NO_LAZY_FETCH", "1"),
            ("GIT_ALLOW_PROTOCOL", ""),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_LITERAL_PATHSPECS", "1"),
        ] {
            assert!(
                envs.iter()
                    .any(|(k, v)| k == var && v.as_deref() == Some(expected)),
                "{var}={expected:?} must be set on the child env: {envs:?}"
            );
        }
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_CONFIG",
            "GIT_GLOB_PATHSPECS",
            "GIT_NOGLOB_PATHSPECS",
            "GIT_ICASE_PATHSPECS",
        ] {
            assert!(
                envs.iter().any(|(k, v)| k == var && v.is_none()),
                "{var} is scrubbed from the child env: {envs:?}"
            );
        }
        for preserved in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
            assert!(
                envs.iter().all(|(k, _)| k != preserved),
                "{preserved} must remain inherited: {envs:?}"
            );
        }
    }

    /// Shared assertions for the untrusted-repo guards that never depend on git's version.
    fn assert_version_independent_guards(cmd: &Command) {
        assert_base_guards(cmd);
        let args = command_args(cmd);
        assert!(
            args.contains(&"--ignore-submodules=dirty".to_string()),
            "submodule worktrees are not hashed: {args:?}"
        );
    }

    fn command_args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn configured_filter_keys_extract_exact_driver_names() {
        let names = configured_filter_driver_names(
            b"filter.simple.clean\0filter.with.dots.process\0filter.Case.smudge\0\
              filter.required-only.required\0diff.not-a-filter.command\0filter.no-command.delay\0",
        );
        assert_eq!(
            names,
            BTreeSet::from([
                b"Case".to_vec(),
                b"required-only".to_vec(),
                b"simple".to_vec(),
                b"with.dots".to_vec(),
            ])
        );
    }

    #[test]
    fn empty_filter_driver_is_neutralized() {
        let overrides = filter_overrides_from_config(b"filter..clean\0filter..process\0").unwrap();
        assert_eq!(
            overrides,
            [
                "filter..clean=",
                "filter..smudge=",
                "filter..process=",
                "filter..required=false"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn equals_in_filter_driver_refuses_entire_inventory() {
        assert!(
            filter_overrides_from_config(b"filter.normal.clean\0filter.probe=x.clean\0").is_none()
        );
    }

    #[test]
    fn filter_inventory_of_a_normal_repo_still_completes() {
        let got = configured_filter_overrides_within(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            FILTER_INVENTORY_TIMEOUT,
        );
        assert!(
            got.is_ok(),
            "a readable repository config is still a complete inventory"
        );
    }

    /// Whatever keeps git from naming a branch, both ways of asking say the same: `p` pins such a
    /// file as detached, after a background refresh as at launch. Only giving up has no answer.
    #[test]
    fn a_repository_that_names_no_branch_is_no_reason_to_give_up() {
        let root = std::env::temp_dir().join(format!("hfv-no-branch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let run = Command::new("git").args(args).current_dir(&root).status();
            assert!(run.unwrap().success(), "{args:?}");
        };
        let asked = |give_up: bool| (head_state(&root), head_state_unless(&root, &|| give_up));
        let none = (None, None);
        assert_eq!(
            asked(false),
            (none.clone(), Some(none.clone())),
            "no repository"
        );
        git(&["init", "-q"]);
        assert_eq!(
            asked(false),
            (none.clone(), Some(none.clone())),
            "no commit"
        );
        std::fs::write(root.join(".git/config"), "[broken").unwrap();
        assert_eq!(configured_filter_overrides(&root), Err(NoFilters::Unusable));
        assert_eq!(asked(false), (none.clone(), Some(none.clone())), "refused");
        assert_eq!(asked(true).1, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A repo-local `include.path` that never yields bytes used to block `git config` forever,
    /// and every viewer query waits on that inventory first. The budget must win, and the result
    /// must be "unavailable" so the query is refused rather than run with an unknown filter set.
    #[cfg(unix)]
    #[test]
    fn filter_inventory_times_out_instead_of_blocking_on_an_included_fifo() {
        let root = std::env::temp_dir().join(format!(
            "hfv-filter-fifo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let init = Command::new("git")
            .env_remove("GIT_CONFIG")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .expect("git init");
        assert!(init.success(), "git init");
        let fifo = root.join("block.fifo");
        let made = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
        assert!(made.success(), "mkfifo");
        let configured = Command::new("git")
            .env_remove("GIT_CONFIG")
            .args(["config", "include.path"])
            .arg(&fifo)
            .current_dir(&root)
            .status()
            .expect("git config");
        assert!(
            configured.success(),
            "writing include.path must not read the included path"
        );

        let started = std::time::Instant::now();
        let got = configured_filter_overrides_within(&root, Duration::from_millis(200));
        assert_eq!(
            got,
            Err(NoFilters::TimedOut),
            "a stalled include is not a complete filter inventory"
        );
        // The included fifo never returns. 2s is 10x the 200ms budget — enough for a loaded
        // runner, still far below an unbounded wait. See AGENTS.md, "Tests prove things
        // deterministically".
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "inventory must return rather than wait on the included fifo: {:?}",
            started.elapsed()
        );
        // A background refresh leaves what is on screen then. It must not take this for a clean
        // repository on no branch.
        std::thread::scope(|scope| {
            scope.spawn(|| assert_eq!(head_state_unless(&root, &|| false), None));
            scope.spawn(|| {
                assert_eq!(refresh_unless(&root, Baseline::Head, None, &|| false), None);
            });
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn invalid_utf8_filter_inventory_is_refused() {
        assert!(filter_overrides_from_config(b"filter.\xff.clean\0").is_none());
    }

    fn sample_filter_overrides() -> Vec<OsString> {
        [
            "filter.hostile.clean=",
            "filter.hostile.smudge=",
            "filter.hostile.process=",
            "filter.hostile.required=false",
        ]
        .into_iter()
        .map(OsString::from)
        .collect()
    }

    /// `base_git_command` configures the shared untrusted-repo environment and global options.
    /// The end-to-end `GIT_CONFIG` → filter-inventory → `status` handoff is proved in
    /// `tests/git_config_env_compat.rs`.
    #[test]
    fn base_git_command_applies_shared_guards() {
        assert_base_guards(&base_git_command(Path::new("/some/repo")));
    }

    /// The shared hardened builder must apply *every* untrusted-repo guard that does not
    /// depend on git's version. This is the regression guard that keeps the Git Service and
    /// the Root Resolver from silently dropping a protection (AC-N2). `--attr-source` is
    /// version-gated (#160), while executable filters are neutralized on both paths.
    #[test]
    fn git_command_applies_every_untrusted_repo_guard() {
        let overrides = sample_filter_overrides();
        for pin_attr_source in [true, false] {
            let cmd = git_command_with(
                Path::new("/some/repo"),
                &["status"],
                pin_attr_source,
                &overrides,
            );
            assert_version_independent_guards(&cmd);
            let args = command_args(&cmd);
            for filter_override in &overrides {
                assert!(
                    args.contains(&filter_override.to_string_lossy().into_owned()),
                    "filter command/required setting neutralized: {args:?}"
                );
            }
        }
    }

    /// git ≥ 2.40: `--attr-source` is pinned to the empty tree so worktree attributes are
    /// ignored. Filter neutralization remains an independent guard for other attr sources.
    #[test]
    fn git_command_pins_attr_source_when_supported() {
        let cmd = git_command_with(Path::new("/some/repo"), &["status"], true, &[]);
        let args = command_args(&cmd);
        assert!(
            args.iter().any(|a| a.starts_with("--attr-source=")),
            "attr-source pinned to the empty tree: {args:?}"
        );
        assert!(
            args.contains(&format!("--attr-source={EMPTY_TREE}")),
            "attr-source uses the empty-tree object: {args:?}"
        );
    }

    /// git < 2.40 (Apple Git 2.39.x): omit `--attr-source` so queries still succeed. The
    /// other hardenings stay on — this is the #160 path, not a security-off switch.
    #[test]
    fn git_command_omits_attr_source_when_unsupported() {
        let cmd = git_command_with(Path::new("/some/repo"), &["status"], false, &[]);
        let args = command_args(&cmd);
        assert!(
            args.iter().all(|a| !a.starts_with("--attr-source=")),
            "attr-source must be omitted on older git: {args:?}"
        );
        assert_version_independent_guards(&cmd);
    }

    /// `status` and `diff` must not descend into a submodule worktree. `rev-parse` is not
    /// one of those commands, and a flag it does not understand must not be added there.
    #[test]
    fn status_and_diff_skip_submodule_worktrees_rev_parse_does_not() {
        let status = command_args(&git_command_with(
            Path::new("/some/repo"),
            &["status", "--porcelain=v1"],
            false,
            &[],
        ));
        let diff = command_args(&git_command_with(
            Path::new("/some/repo"),
            &["diff", "--no-ext-diff"],
            false,
            &[],
        ));
        let rev = command_args(&git_command_with(
            Path::new("/some/repo"),
            &["rev-parse", "--show-toplevel"],
            false,
            &[],
        ));
        assert!(status.contains(&"--ignore-submodules=dirty".to_string()));
        assert!(diff.contains(&"--ignore-submodules=dirty".to_string()));
        assert!(
            rev.iter().all(|arg| arg != "--ignore-submodules=dirty"),
            "rev-parse must not grow a status/diff flag: {rev:?}"
        );
    }

    /// The live builder's `--attr-source` decision must match the probe, so a runner's git
    /// version cannot silently desync the two.
    #[test]
    fn live_git_command_matches_attr_source_probe() {
        let cmd = git_command(Path::new(env!("CARGO_MANIFEST_DIR")), &["status"]);
        let args = command_args(&cmd);
        let pinned = args.iter().any(|a| a.starts_with("--attr-source="));
        assert_eq!(
            pinned,
            attr_source_supported(),
            "live git_command attr-source pin must match the probe: {args:?}"
        );
    }

    // ---- classify: every porcelain XY code → Status -----------------------------

    /// Table-driven coverage for [`classify`]: each row is a (code, expected) pair
    /// hitting a distinct branch — untracked, deleted, added, the catch-all modified,
    /// the empty/ignored `None` fallback, and an unknown-but-nonempty code.
    #[test]
    fn classify_maps_every_status_code_branch() {
        let cases: &[(&str, Option<Status>)] = &[
            // Untracked — the `??` branch.
            ("??", Some(Status::Untracked)),
            // Deleted — any code containing `D` (staged, unstaged, both).
            (" D", Some(Status::Deleted)),
            ("D ", Some(Status::Deleted)),
            ("DD", Some(Status::Deleted)),
            ("MD", Some(Status::Deleted)), // `D` wins over `M`
            ("AD", Some(Status::Deleted)), // `D` wins over `A`
            // Added — any code containing `A` and NOT `D`.
            ("A ", Some(Status::Added)),
            (" A", Some(Status::Added)),
            ("AM", Some(Status::Added)), // `A` wins over `M`
            // Modified — the catch-all for non-empty, non-untracked, non-D/A codes.
            (" M", Some(Status::Modified)),
            ("M ", Some(Status::Modified)),
            ("MM", Some(Status::Modified)),
            ("MR", Some(Status::Modified)),
            ("MC", Some(Status::Modified)),
            ("MT", Some(Status::Modified)),
            ("RM", Some(Status::Modified)),
            ("CM", Some(Status::Modified)),
            ("TM", Some(Status::Modified)),
            // Empty / whitespace-only → None (unmodified / ignored branch).
            ("", None),
            ("  ", None),
            // Unknown but non-empty code that is neither D/A/M/R/C/T/U → the catch-all
            // maps it to Modified (the trailing `else`). `!` is git's ignored marker,
            // which also falls here: `!`.trim().is_empty() is false → Modified.
            ("!!", Some(Status::Modified)),
            ("UU", Some(Status::Modified)), // unmerged — still mapped to Modified
            ("XY", Some(Status::Modified)), // unknown letters → Modified
        ];
        for (code, expected) in cases {
            assert_eq!(
                classify(code),
                *expected,
                "classify({code:?}) — branch coverage"
            );
        }
    }

    // ---- classify_name_status: every --name-status letter → Status -------------

    /// Table-driven coverage for [`classify_name_status`]: every recognized letter
    /// plus the unknown-letter `None` fallback.
    #[test]
    fn classify_name_status_maps_every_letter() {
        let cases: &[(&str, Option<Status>)] = &[
            ("A", Some(Status::Added)),
            ("D", Some(Status::Deleted)),
            ("M", Some(Status::Modified)),
            ("T", Some(Status::Modified)), // type change → Modified
            ("R", Some(Status::Modified)), // rename → Modified
            ("C", Some(Status::Modified)), // copy → Modified
            // Unknown letters / empty / garbage → None.
            ("X", None),
            ("", None),
            ("Z", None),
            ("?", None),
        ];
        for (code, expected) in cases {
            assert_eq!(
                classify_name_status(code),
                *expected,
                "classify_name_status({code:?}) — letter coverage"
            );
        }
    }

    // ---- parse_porcelain_status: malformed / truncated / edge inputs ----------

    /// Helper: build a `-z` porcelain byte stream by NUL-joining the given field
    /// slices and trailing a NUL terminator (as git emits).
    fn porcelain_bytes(fields: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for f in fields {
            out.extend_from_slice(f);
            out.push(0);
        }
        out
    }

    /// Empty input (git produced no output) → empty map. Covers the no-records branch.
    #[test]
    fn parse_porcelain_status_empty_input() {
        assert!(parse_porcelain_status(b"").is_empty());
        assert!(parse_porcelain_status(&porcelain_bytes(&[])).is_empty());
    }

    /// A record shorter than 3 bytes (`<XY SP path>` minimum) is skipped, not a panic.
    /// Covers the `rec.len() < 3` defensive branch.
    #[test]
    fn parse_porcelain_status_skips_truncated_records() {
        // 0-byte, 1-byte, and 2-byte (exactly the code, no space/path) records.
        let out = porcelain_bytes(&[b"", b"X", b"XY", b" M mod.txt"]);
        let map = parse_porcelain_status(&out);
        assert_eq!(map.len(), 1, "only the well-formed record survives");
        assert_eq!(map.get(&PathBuf::from("mod.txt")), Some(&Status::Modified));
    }

    /// A record whose first two bytes are invalid UTF-8 still parses (the `unwrap_or("")`
    /// branch): `from_utf8` fails, code becomes "", `classify("")` → None, so the
    /// record is dropped rather than crashing.
    #[test]
    fn parse_porcelain_status_invalid_utf8_code_is_dropped() {
        // 0xFF 0xFF is not valid UTF-8; code resolves to "" → classify → None → dropped.
        let bad_code = [0xFFu8, 0xFF, b' ', b'p'];
        let out = porcelain_bytes(&[&bad_code, b" M ok.txt"]);
        let map = parse_porcelain_status(&out);
        assert_eq!(
            map.len(),
            1,
            "invalid-utf8 code is dropped, the next record still parses"
        );
        assert_eq!(map.get(&PathBuf::from("ok.txt")), Some(&Status::Modified));
    }

    /// A rename record (`R…`) is followed by a separate NUL field with the old path;
    /// the parser must consume that extra field so the NEW path is keyed and the next
    /// record is not mis-parsed. This is the most fragile porcelain parse case.
    #[test]
    fn parse_porcelain_status_rename_consumes_old_path_field() {
        // "RM new.txt\0old.txt\0 M after.txt" — R record + old path + trailing record.
        let out = porcelain_bytes(&[b"RM new.txt", b"old.txt", b" M after.txt"]);
        let map = parse_porcelain_status(&out);
        assert_eq!(
            map.get(&PathBuf::from("new.txt")),
            Some(&Status::Modified),
            "rename's NEW path is keyed (R → Modified)"
        );
        assert!(
            !map.contains_key(&PathBuf::from("old.txt")),
            "rename's old path is consumed as the extra field, not keyed"
        );
        assert_eq!(
            map.get(&PathBuf::from("after.txt")),
            Some(&Status::Modified),
            "the record after the rename parses correctly (no desync)"
        );
    }

    /// A copy record (`C…`) likewise consumes its old-path field.
    #[test]
    fn parse_porcelain_status_copy_consumes_old_path_field() {
        let out = porcelain_bytes(&[b"CM c.txt", b"orig.txt", b"?? untracked.txt"]);
        let map = parse_porcelain_status(&out);
        assert_eq!(map.get(&PathBuf::from("c.txt")), Some(&Status::Modified));
        assert!(!map.contains_key(&PathBuf::from("orig.txt")));
        assert_eq!(
            map.get(&PathBuf::from("untracked.txt")),
            Some(&Status::Untracked)
        );
    }

    /// A rename record whose trailing old-path field is MISSING (truncated stream)
    /// must not panic: `fields.next()` returns None, the record's new path is still
    /// keyed, and the loop ends cleanly.
    #[test]
    fn parse_porcelain_status_rename_with_missing_old_field_does_not_panic() {
        let out = porcelain_bytes(&[b"RM only.txt"]); // no old-path field follows
        let map = parse_porcelain_status(&out);
        assert_eq!(map.get(&PathBuf::from("only.txt")), Some(&Status::Modified));
    }

    /// NUL-delimited edge cases: paths containing bytes that look like the porcelain
    /// separator (space) or high-bit bytes pass through verbatim because the parser
    /// slices on NUL, not on spaces.
    #[test]
    fn parse_porcelain_status_preserves_paths_with_spaces_and_high_bytes() {
        // Path "my file.txt" (with a space) and a non-ASCII path.
        let out = porcelain_bytes(&[b"?? my file.txt", "?? résumé.txt".as_bytes()]);
        let map = parse_porcelain_status(&out);
        assert_eq!(
            map.get(&PathBuf::from("my file.txt")),
            Some(&Status::Untracked)
        );
        assert_eq!(
            map.get(&PathBuf::from("résumé.txt")),
            Some(&Status::Untracked)
        );
    }

    /// An unknown XY code (letters git never emits in porcelain v1) still maps through
    /// the catch-all → Modified, so the parser never silently drops a recognizable
    /// change because of an unfamiliar code.
    #[test]
    fn parse_porcelain_status_unknown_xy_code_maps_to_modified() {
        let out = porcelain_bytes(&[b"ZZ weird.txt"]);
        let map = parse_porcelain_status(&out);
        assert_eq!(
            map.get(&PathBuf::from("weird.txt")),
            Some(&Status::Modified),
            "unknown XY code falls through classify → Modified"
        );
    }

    // ---- parse_name_status: malformed / truncated / edge inputs ----------------

    /// Helper: build a `-z` name-status byte stream by NUL-joining fields + terminator.
    fn name_status_bytes(fields: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for f in fields {
            out.extend_from_slice(f);
            out.push(0);
        }
        out
    }

    /// Empty input → empty map.
    #[test]
    fn parse_name_status_empty_input() {
        assert!(parse_name_status(b"").is_empty());
        assert!(parse_name_status(&name_status_bytes(&[])).is_empty());
    }

    /// Rename/copy triples (`code, old, new`) key the NEW path and consume the old.
    #[test]
    fn parse_name_status_rename_triple_keys_new_path() {
        let out = name_status_bytes(&[b"R100", b"old.txt", b"new.txt", b"M", b"mod.txt"]);
        let map = parse_name_status(&out);
        assert_eq!(map.get(&PathBuf::from("new.txt")), Some(&Status::Modified));
        assert!(!map.contains_key(&PathBuf::from("old.txt")));
        assert_eq!(map.get(&PathBuf::from("mod.txt")), Some(&Status::Modified));
    }

    #[test]
    fn parse_name_status_copy_triple_keys_new_path() {
        let out = name_status_bytes(&[b"C100", b"src.txt", b"dst.txt", b"A", b"add.txt"]);
        let map = parse_name_status(&out);
        assert_eq!(map.get(&PathBuf::from("dst.txt")), Some(&Status::Modified));
        assert!(!map.contains_key(&PathBuf::from("src.txt")));
        assert_eq!(map.get(&PathBuf::from("add.txt")), Some(&Status::Added));
    }

    /// A rename record missing its trailing new-path field (truncated stream) must
    /// not panic: the loop breaks on `None` from `fields.next()`.
    #[test]
    fn parse_name_status_rename_with_missing_new_field_breaks_cleanly() {
        let out = name_status_bytes(&[b"R100", b"old.txt"]); // no new-path field
        let map = parse_name_status(&out);
        assert!(map.is_empty(), "truncated rename triple yields no entry");
    }

    /// A code whose first byte is invalid UTF-8 resolves to "" via `unwrap_or("")`,
    /// so `classify_name_status("")` → None and the record is dropped (no panic).
    #[test]
    fn parse_name_status_invalid_utf8_code_is_dropped() {
        let bad_code = [0xFFu8, 0xFF];
        let out = name_status_bytes(&[&bad_code, b"p.txt", b"M", b"ok.txt"]);
        let map = parse_name_status(&out);
        assert_eq!(
            map.len(),
            1,
            "invalid-utf8 code dropped, next record parses"
        );
        assert_eq!(map.get(&PathBuf::from("ok.txt")), Some(&Status::Modified));
    }

    /// An unknown code letter (not A/D/M/T/R/C) → None → the record is dropped.
    #[test]
    fn parse_name_status_unknown_code_letter_is_dropped() {
        let out = name_status_bytes(&[b"X", b"weird.txt", b"M", b"ok.txt"]);
        let map = parse_name_status(&out);
        assert_eq!(map.len(), 1, "unknown letter dropped");
        assert_eq!(map.get(&PathBuf::from("ok.txt")), Some(&Status::Modified));
    }

    /// A code field with trailing content beyond the first char is still mapped by its
    /// leading letter (e.g. `R100`, `C75`, `M100`), matching git's name-status format.
    #[test]
    fn parse_name_status_maps_by_leading_letter_ignoring_trailing_digits() {
        let out = name_status_bytes(&[b"A100", b"a.txt", b"D100", b"d.txt", b"M100", b"m.txt"]);
        let map = parse_name_status(&out);
        assert_eq!(map.get(&PathBuf::from("a.txt")), Some(&Status::Added));
        assert_eq!(map.get(&PathBuf::from("d.txt")), Some(&Status::Deleted));
        assert_eq!(map.get(&PathBuf::from("m.txt")), Some(&Status::Modified));
    }

    /// Paths with spaces and high-bit bytes round-trip verbatim (NUL-delimited parse).
    #[test]
    fn parse_name_status_preserves_paths_with_spaces_and_high_bytes() {
        let out = name_status_bytes(&[b"M", b"my file.txt", b"A", "résumé.txt".as_bytes()]);
        let map = parse_name_status(&out);
        assert_eq!(
            map.get(&PathBuf::from("my file.txt")),
            Some(&Status::Modified)
        );
        assert_eq!(map.get(&PathBuf::from("résumé.txt")), Some(&Status::Added));
    }
}
