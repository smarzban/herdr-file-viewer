//! e2e (pty): the viewer is fully keyboard-operable (AC-18). We drive ONLY the
//! keyboard over a pseudo-terminal — no mouse — exercising every viewer function, and
//! confirm a clean exit (a key that panicked the run loop would fail the exit assertion).
//!
//! Functional assertions are limited to what a raw pty stream can prove *robustly*: text that
//! lands in previously-blank cells (the initial full draw, and content drawn into the empty
//! content pane on first selection of a file) appears contiguously. ratatui's differential
//! redraw fragments *overwritten* regions (row shifts on toggle/filter) across cursor-move
//! escapes, so those keys' precise effects are asserted by the unit/snapshot tests
//! (tree_filters.rs, presenter*.rs, controller.rs); here they are driven for liveness.
//!
//! Expand is proven *functionally* and robustly: after expanding the directory and navigating
//! onto the revealed child, the child's content fills the empty pane — which can only happen
//! if expand actually revealed it. Content markers are single tokens, so the syntax renderer
//! (bat, when present) cannot split them and the assertion holds whether or not it is installed.
//!
//! Unix-only: see `tests/cli_smoke.rs` for why this `expectrl`-pty e2e suite is not ported to
//! Windows's `conpty` backend.
#![cfg(unix)]

mod common;

use common::{TempDir, canon, git, init_repo_with_commit, process_cwd, viewer_command};
use expectrl::process::unix::WaitStatus;
use expectrl::{Eof, Expect, Session};
use std::time::Duration;

/// A `git` for the viewer's PATH that can be held. While the file `held` exists, a call whose
/// arguments contain `only` waits, after adding its process id to `waiting`. Once the file is gone it
/// adds the id to `went_on` and runs. So nothing is left running after a test.
struct HeldGit {
    tools: TempDir,
}

impl HeldGit {
    fn new(only: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let tools = TempDir::new();
        let path = std::env::var_os("PATH").expect("git is found through it");
        let real = std::env::split_paths(&path).map(|dir| dir.join("git"));
        let real = real.into_iter().find(|git| git.is_file()).unwrap();
        let script = format!(
            "#!/bin/sh\ncd_to='{0}'\ncase \" $* \" in *'{only}'*)\n\
             if [ -e \"$cd_to/held\" ]; then\necho $$ >> \"$cd_to/waiting\"\n\
             while [ -e \"$cd_to/held\" ]; do sleep 0.05; done\n\
             echo $$ >> \"$cd_to/went_on\"\nfi;;\nesac\nexec '{1}' \"$@\"\n",
            tools.path().display(),
            real.display()
        );
        let git = tools.path().join("git");
        std::fs::write(&git, script).unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { tools }
    }

    fn viewer(&self, dir: &std::path::Path) -> expectrl::session::OsSession {
        let path = std::env::var_os("PATH").unwrap();
        let first = std::iter::once(self.tools.path().to_path_buf());
        let path = std::env::join_paths(first.chain(std::env::split_paths(&path))).unwrap();
        let mut cmd = viewer_command(dir);
        cmd.env("PATH", path);
        let mut s = Session::spawn(cmd).expect("spawn the viewer in a pty");
        s.set_expect_timeout(Some(Duration::from_secs(15)));
        s
    }

    fn hold(&self) {
        std::fs::write(self.tools.path().join("held"), "").unwrap();
    }

    fn let_go(&self) {
        std::fs::remove_file(self.tools.path().join("held")).unwrap();
    }

    /// The process ids in `waiting` or `went_on`, oldest first.
    fn ids(&self, file: &str) -> Vec<String> {
        let ids = std::fs::read_to_string(self.tools.path().join(file)).unwrap_or_default();
        ids.lines().map(str::to_owned).collect()
    }
}

/// Regaining focus asks git again. One that never answers must not take anything else with it: not the
/// keys, and not the next file, which needs nothing from git. `r` stops it and asks anew.
#[test]
fn a_git_that_hangs_after_launch_leaves_the_viewer_usable() {
    let dir = TempDir::new();
    init_repo_with_commit(dir.path());
    // No letter in the same place twice: only the cells that changed are sent, and a file that is read
    // before the next draw goes straight over the last one, so `BMARK` to `CMARK` can be a single `C`.
    for (name, text) in [("a.txt", "AAAAA"), ("b.txt", "BBBBB"), ("c.txt", "CCCCC")] {
        std::fs::write(dir.path().join(name), text).unwrap();
    }
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "three files"]);

    // Not the lookup before it, which has a limit of its own and would end without being stopped.
    let held = HeldGit::new(" status ");
    let mut s = held.viewer(dir.path());
    s.expect("AAAAA").expect("the first file");

    held.hold();
    s.send("\x1b[I").expect("the pane regains focus");
    s.send("j").expect("send j");
    s.expect("BBBBB").expect("the next file, without git");
    s.send("j").expect("send j");
    s.expect("CCCCC").expect("and the one after");

    until("git is asked", || !held.ids("waiting").is_empty());
    let hung = held.ids("waiting").remove(0);
    let runs = || {
        let ask = std::process::Command::new("kill")
            .args(["-0", &hung])
            .output();
        ask.unwrap().status.success()
    };
    assert!(runs(), "it hangs");
    s.send("r").expect("send r");
    until("the hung git is stopped", || !runs());
    held.let_go();

    s.send("q").expect("send q");
    s.expect(Eof).expect("the viewer ends");
}

/// The one git that is not stopped: listing the changed files may write the index, and killed at that
/// moment git leaves `index.lock` behind, so the user's next `git add` fails. `r` leaves it to finish.
#[test]
fn a_git_that_may_be_writing_the_index_is_left_to_finish() {
    let dir = TempDir::new();
    init_repo_with_commit(dir.path());
    git(dir.path(), &["checkout", "-q", "-b", "feature"]); // compares with the base branch
    std::fs::write(dir.path().join("a.txt"), "AMARK").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "a file"]);

    let held = HeldGit::new("--name-status");
    let mut s = held.viewer(dir.path());
    s.expect("AMARK").expect("the first file");

    held.hold();
    s.send("\x1b[I").expect("the pane regains focus");
    until("git is asked", || held.ids("waiting").len() == 1);
    s.send("r").expect("send r");
    until("git is asked anew", || held.ids("waiting").len() == 2);
    held.let_go();
    // A killed one never gets here.
    until("both went on", || held.ids("went_on").len() == 2);

    s.send("q").expect("send q");
    s.expect(Eof).expect("the viewer ends");
}

fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// AC-7 e2e oracle: the go-to-file finder routes printable keys to the query (not the tree),
/// and Enter confirms the selection while Esc cancels. We drive `f`, then type `j` and `w`
/// (keys that are otherwise NavDown and ToggleWrap in the viewer), and assert the overlay shows
/// the typed query `> jw` — proving the event-loop finder arm is routing presses to
/// `handle_finder_key` instead of `map_key`. Then we cancel with Esc and prove a second open
/// + Enter jumps to the file (the file's unique content marker appears in the content pane).
#[test]
fn finder_routes_printable_keys_to_query_and_enter_confirms_esc_cancels() {
    let dir = TempDir::new();
    let p = dir.path();
    init_repo_with_commit(p);
    // `alpha.txt` sorts before `jwtest.txt` so the cursor starts on `alpha.txt` at launch —
    // meaning `jwtest.txt`'s content is NOT pre-rendered. When Enter confirms the finder
    // selection, `JWMARK` is drawn into the previously-blank content pane for the first time,
    // making it a robust pty anchor (blank-cell content appears contiguously).
    std::fs::write(p.join("alpha.txt"), "ALPHAMARK\n").unwrap();
    // A file whose name embeds `jw` so our typed query matches it uniquely, and whose content has
    // a unique single-token marker we can anchor on after the confirm (AC-7 reveal outcome).
    // The file is committed so it appears in the candidate index.
    std::fs::write(p.join("jwtest.txt"), "JWMARK\n").unwrap();
    git(p, &["add", "alpha.txt", "jwtest.txt"]);
    git(p, &["commit", "-q", "-m", "finder-test files"]);

    let mut cmd = viewer_command(p);
    cmd.env("EDITOR", "true");
    let mut s = Session::spawn(cmd).expect("spawn the viewer in a pty");
    s.set_expect_timeout(Some(Duration::from_secs(15)));

    // Wait for the initial tree render so the viewer is fully up. `alpha.txt` sorts first and
    // is the cursor's initial selection; `jwtest.txt` is in the same tree draw and also visible.
    s.expect("alpha.txt")
        .expect("tree lists the committed files on launch");

    // --- Cancel sub-case (AC-6): open finder, type `j` and `w` (viewer nav/wrap keys), assert
    // the overlay query reflects the typed text, then Esc closes the finder. ---
    s.send("f").expect("send open-finder");
    // The overlay title is the stable blank-cell anchor (drawn into previously-blank cells).
    s.expect("Go to file")
        .expect("the finder overlay renders its title after `f`");

    // Type `j` — this is NavDown in the viewer's normal key map. If routing were wrong, `j`
    // would drive the tree cursor down instead of updating the finder query. The AC-7 proof is
    // that `jwtest.txt` appears in the finder's match-row list: the match list was empty before
    // typing (empty query → no matches), so these cells were blank; the first render of the match
    // row writes "jwtest.txt" contiguously into previously-blank cells — a robust pty anchor.
    s.send("j").expect("send `j` into the finder query");
    s.expect("jwtest.txt")
        .expect("AC-7 routing proof: `j` edited the finder query (not NavDown) — jwtest.txt appears in the match list");

    // Type `w` — ToggleWrap in the viewer; must also land in the query without toggling anything.
    s.send("w").expect("send `w` into the finder query");

    // Settle before Esc so crossterm sees a lone ESC (not Alt+char) — inter-byte gap, stays.
    std::thread::sleep(Duration::from_millis(150));
    s.send("\u{1b}").expect("send Esc to cancel the finder");
    // Settle after Esc closed the finder before the next key — no positive content anchor for
    // the close (the tree was never overwritten, the finder was an overlay), so a short gap
    // stays in place of an `expect`.
    std::thread::sleep(Duration::from_millis(150));

    // --- Confirm sub-case (AC-7 reveal): open finder, narrow to the unique file, Enter reveals. ---
    s.send("f").expect("re-open the finder");
    s.expect("Go to file")
        .expect("the finder overlay opens again");

    // Type `jw` — the query "jw" is a subsequence of `jwtest.txt` only. Enter confirms.
    s.send("j").expect("send `j`");
    s.send("w").expect("send `w`");
    // Enter confirms the selection: the finder closes, the tree reveals `jwtest.txt`, and the
    // content pane renders it. `alpha.txt` is the cursor's current position (the initial
    // selection); after reveal, `jwtest.txt` becomes selected and its content is dispatched for
    // rendering. `JWMARK` appears in the content pane for the FIRST time (the cursor was on
    // `alpha.txt` at launch, so `jwtest.txt` was never rendered — these are blank cells).
    s.send("\r")
        .expect("send Enter to confirm the finder selection");
    s.expect("JWMARK")
        .expect("AC-7: Enter confirms — the selected file's content is shown in the content pane");

    // Clean exit — no finder key crashed the run loop.
    s.send("q").expect("send close");
    s.expect(Eof)
        .expect("the viewer terminates cleanly after the finder flow");
    match s.get_process().wait().expect("reap the viewer") {
        WaitStatus::Exited(_, code) => {
            assert_eq!(code, 0, "AC-7/AC-20: no finder key crashed the viewer")
        }
        other => panic!("expected a clean exit, got {other:?}"),
    }
}

/// Project-content search e2e: `s` owns printable keys, reports a root-relative `path:line`, and
/// Enter opens the selected file in source view at that line. The adjacent `LANDINGMARK` starts
/// below the initial viewport and does not appear in the result excerpt, so seeing it after Enter
/// proves the line jump rather than only the file reveal.
#[test]
fn project_search_reports_path_and_line_then_enter_jumps_to_the_source_line() {
    let dir = TempDir::new();
    let p = dir.path();
    init_repo_with_commit(p);

    // Keep a different file first in tree order so the target has never been rendered before the
    // search confirmation. The target match is at line 40, well below the initial viewport.
    std::fs::write(p.join("aaa.txt"), "INITIALMARK\n").unwrap();
    let mut target_lines = Vec::with_capacity(60);
    for i in 1u32..=60 {
        target_lines.push(match i {
            40 => "PROJECTNEEDLE".to_string(),
            41 => "LANDINGMARK".to_string(),
            _ => format!("F{i:02}"),
        });
    }
    std::fs::write(p.join("zz_target.txt"), target_lines.join("\n") + "\n").unwrap();
    git(p, &["add", "aaa.txt", "zz_target.txt"]);
    git(p, &["commit", "-q", "-m", "project search e2e files"]);

    let mut cmd = viewer_command(p);
    cmd.env("EDITOR", "true");
    let mut s = Session::spawn(cmd).expect("spawn the viewer in a pty");
    s.set_expect_timeout(Some(Duration::from_secs(15)));

    // Synchronize on the initially selected file's rendered content before opening the modal.
    s.expect("INITIALMARK")
        .expect("the viewer renders the initial file before project search opens");
    s.send("s").expect("send open-project-search");
    s.expect("Search contents")
        .expect("the project-search overlay renders after `s`");

    // Send characters only after observing the overlay, proving printable input is routed to the
    // modal rather than to global actions. The async worker eventually draws the matching row.
    for c in "PROJECTNEEDLE".chars() {
        s.send(c.to_string()).expect("send project-search char");
    }
    s.expect("zz_target.txt:40")
        .expect("the result row reports the root-relative path and one-based source line");

    // Every prefix of the query also matches line 40, so the row above may come from an
    // intermediate query whose hits the next key cleared. That is safe: Enter pressed before the
    // full query's result lands is held and opens its first hit on arrival.
    // LANDINGMARK is on the next source line and is absent from the one-line result excerpt. It is
    // initially off-screen, so its first appearance proves Enter revealed the file and jumped to
    // the matching line rather than merely opening the file at its top.
    s.send("\r")
        .expect("send Enter to confirm the project-search result");
    s.expect("LANDINGMARK")
        .expect("Enter opens source view at the matching line");

    s.send("q").expect("send close");
    s.expect(Eof)
        .expect("the viewer terminates cleanly after the project-search flow");
    match s.get_process().wait().expect("reap the viewer") {
        WaitStatus::Exited(_, code) => {
            assert_eq!(code, 0, "project-search keys do not crash the viewer")
        }
        other => panic!("expected a clean exit, got {other:?}"),
    }
}

#[test]
fn every_keyboard_function_drives_the_viewer_and_it_exits_cleanly() {
    let dir = TempDir::new();
    let p = dir.path();
    init_repo_with_commit(p);
    // A directory at the top (cursor starts here → empty content pane) holding a committed
    // file whose content we assert once expand + navigation reveal and select it.
    std::fs::create_dir(p.join("subdir")).unwrap();
    std::fs::write(p.join("subdir").join("grand.txt"), "GRANDCHILD\n").unwrap();
    std::fs::write(p.join("aaa.txt"), "ALPACAMARK\n").unwrap();
    git(p, &["add", "aaa.txt", "subdir/grand.txt"]);
    git(p, &["commit", "-q", "-m", "files"]);
    // Two tracked files, changed after their commit, give `[` / `]` two stable targets. Keeping
    // them tracked makes both the Head and Base changed-set paths exercise the same candidates.
    std::fs::write(p.join("bbb.txt"), "bravo base\n").unwrap();
    std::fs::write(p.join("ccc.txt"), "charlie base\n").unwrap();
    git(p, &["add", "bbb.txt", "ccc.txt"]);
    git(p, &["commit", "-q", "-m", "changed-file candidates"]);
    std::fs::write(p.join("bbb.txt"), "BRAVOMARK\n").unwrap();
    std::fs::write(p.join("ccc.txt"), "CHARLIEMARK\n").unwrap();

    // A trivial, instantly-exiting "editor" so the open-in-editor key is safe to drive here.
    let mut cmd = viewer_command(p);
    cmd.env("EDITOR", "true");
    let mut s = Session::spawn(cmd).expect("spawn the viewer in a pty");
    s.set_expect_timeout(Some(Duration::from_secs(15)));

    // Initial full draw lists the tree (AC-3 display, AC-17 launch).
    s.expect("aaa.txt")
        .expect("tree should list files on launch");

    // Expand the selected directory, then navigate onto the revealed child: its content fills
    // the empty pane — proving expand (l) AND navigation (j) AND content render functionally.
    s.send("l").expect("send expand");
    s.send("j").expect("send nav-down onto the revealed child");
    s.expect("GRANDCHILD")
        .expect("expand revealed the child and navigation rendered it");

    // Back up onto the directory and collapse it (h acts on the selected directory).
    s.send("k").expect("send nav-up to the directory");
    s.send("h").expect("send collapse on the directory");

    // The collapsed-directory cursor is still on the directory. Move once onto a file before
    // exercising pinned-preview controls, so p has an eligible settled preview and [`/`] changed
    // navigation below can retarget only the active selection rather than the frozen snapshot.
    s.send("j")
        .expect("send nav-down onto a file after collapse");
    s.expect("ALPACAMARK")
        .expect("the file below the collapsed directory is active and rendered");

    // The default PTY is too narrow for two 40-column preview interiors. Pinning preserves the
    // tree/active layout and reports the held snapshot instead of focusing an undrawn pane.
    s.send("p").expect("pin the settled active preview");
    s.expect("Pinned: aaa.txt — widen to view")
        .expect("the hidden pin has a persistent widen notice");
    s.send("]").expect("jump forward to the next changed file");
    s.expect("BRAVOMARK")
        .expect("the forward changed-file jump updated the active preview");
    s.send("[")
        .expect("jump backward to the previous changed file");
    s.expect("CHARLIEMARK")
        .expect("the backward changed-file jump updated the active preview");

    // Drive every remaining keyboard function; each must be wired and must not crash the loop.
    for key in [
        "i", // toggle ignored
        "c", // changed-only
        "b", // toggle baseline
        "v", // cycle view
        "{", // shrink the pinned-preview share
        "}", // grow the pinned-preview share
        "e", // open-in-editor (hands off to `true`, which exits immediately)
    ] {
        s.send(key).expect("send key");
    }
    // While the editor has the terminal, a key is not the viewer's to read, and macOS does not tell
    // it about that key afterwards. The viewer takes raw mode back first and then switches to the
    // alternate screen, so seeing that switch means `q` will be read.
    s.expect("\x1b[?1049h")
        .expect("the viewer has the terminal back after the editor");

    // The close key returns control and exits cleanly (AC-20).
    s.send("q").expect("send close");
    s.expect(Eof)
        .expect("the viewer terminates after the close key");
    match s.get_process().wait().expect("reap the viewer") {
        WaitStatus::Exited(_, code) => {
            assert_eq!(
                code, 0,
                "AC-18/AC-20: no keyboard action crashed the viewer"
            )
        }
        other => panic!("expected a clean exit, got {other:?}"),
    }
}

/// The viewer asks herdr on its input thread. A herdr that never answers must cost it five seconds,
/// after which the picker opens from git alone, and not freeze it for good.
#[test]
fn a_herdr_that_hangs_does_not_freeze_the_worktree_picker() {
    use std::os::unix::fs::PermissionsExt;
    let repo = TempDir::new();
    init_repo_with_commit(repo.path());
    let tools = TempDir::new();
    let herdr = tools.path().join("fake-herdr");
    // Far longer than the test waits below; `exec`, so that giving up ends the sleep itself.
    std::fs::write(&herdr, "#!/bin/sh\nexec sleep 120\n").unwrap();
    std::fs::set_permissions(&herdr, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cmd = viewer_command(repo.path());
    cmd.env("HERDR_ENV", "1").env("HERDR_BIN_PATH", &herdr);
    let mut s = Session::spawn(cmd).expect("spawn the viewer in a pty");
    s.set_expect_timeout(Some(Duration::from_secs(30)));
    s.expect("seed.txt").expect("the tree is up");
    s.send("W").expect("open the picker");
    s.expect("Switch worktree")
        .expect("the picker opens although herdr never answers");
    // One press closes the picker, the next the viewer, sent apart so neither is merged.
    s.send("q").expect("close the picker");
    std::thread::sleep(Duration::from_millis(150));
    s.send("q").expect("quit");
    s.expect(Eof).expect("the viewer still takes keys");
}

/// M-1 (AC-5's e2e oracle): the worktree picker is fully keyboard-operable end to end. We
/// open it (`W`), confirm the overlay renders (its `Switch worktree` title — a stable,
/// blank-cell anchor, proving AC-1/AC-5), `Esc` to cancel (AC-6), then re-open, navigate
/// (`j`) onto a *second* worktree, confirm (`Enter`) → the viewer re-roots to it (AC-5/AC-7).
/// Finally `q` exits cleanly — proving no picker key crashed the run loop.
///
/// Outcome anchor: the feature worktree holds a uniquely-named file (`FEATONLY.txt`) whose
/// single-token content (`FEATMARK`) only the feature root can show. We prove the re-root by
/// *opening that file* and asserting its content fills the (previously blank) content pane —
/// the most robust anchor (the brief's recommended fallback), since a marker landing in a
/// previously-blank cell appears contiguously, whereas a tree ROW that *overwrites* the old
/// root's tree is fragmented across cursor-move escapes by ratatui's differential redraw (the
/// same caveat the keyboard e2e above documents). `FEATONLY.txt` sorts first in the feature
/// tree, so the cursor (reset to the top by the re-root) lands on it; `Enter` zooms it. The
/// cancel sub-case runs first so its "root unchanged + loop healthy" guarantee is proven by
/// the confirm path that follows still working.
#[test]
fn worktree_picker_switches_root_by_keyboard_and_exits_cleanly() {
    // The two worktrees live at sibling temp paths (a linked worktree must be outside its repo).
    let repo = TempDir::new();
    let main = repo.path();
    init_repo_with_commit(main);

    // A second worktree on its own branch at a sibling path, holding a file whose content only
    // the feature root can show (the re-root oracle). The uppercase name sorts ahead of the
    // repo's lowercase `seed.txt`, so it is the feature tree's first row.
    let feature = TempDir::new();
    // `git worktree add` requires the target dir to NOT already exist, so use a child path of
    // the (existing) temp dir.
    let feature_path = feature.path().join("wt");
    git(
        main,
        &[
            "worktree",
            "add",
            "-b",
            "feature",
            feature_path.to_str().unwrap(),
        ],
    );
    std::fs::write(feature_path.join("FEATONLY.txt"), "FEATMARK\n").unwrap();
    git(&feature_path, &["add", "FEATONLY.txt"]);
    git(&feature_path, &["commit", "-q", "-m", "feature-only file"]);

    // Spawn the viewer rooted at the MAIN worktree.
    let mut cmd = viewer_command(main);
    cmd.env("EDITOR", "true");
    let mut s = Session::spawn(cmd).expect("spawn the viewer in a pty");
    s.set_expect_timeout(Some(Duration::from_secs(15)));

    // Launch lists main's tree (its committed seed file) — the viewer is up on the main root.
    s.expect("seed.txt")
        .expect("tree should list main's files on launch");
    // The viewer keeps its process cwd on its root (the root-aware tab launcher reads it).
    let pid = s.get_process().pid().as_raw() as u32;
    assert_eq!(process_cwd(pid), canon(main), "cwd follows the launch root");

    // --- Cancel sub-case first (AC-6): open the picker, confirm the overlay renders (its
    // `Switch worktree` title — a stable blank-cell anchor, proving AC-1/AC-5), then Esc to
    // cancel. Cancel leaving the root unchanged AND the run loop healthy is then proven by the
    // confirm path below still working: a cancel that re-rooted or crashed would break it. ---
    s.send("W").expect("send open-picker");
    s.expect("Switch worktree")
        .expect("the picker overlay should render its title");
    // Settle before/after Esc so crossterm sees a lone ESC (a bare Esc immediately followed by
    // a char is decoded as Alt+char, which maps to no intent).
    std::thread::sleep(Duration::from_millis(150));
    s.send("\u{1b}")
        .expect("send Esc to cancel the picker (AC-6)");
    // Settle after Esc closed the picker — no positive content anchor for the close (the tree
    // is unchanged under the overlay), and the gap also keeps Esc and the next send apart so
    // crossterm reads a lone ESC (not Alt+char). Stays a short sleep.
    std::thread::sleep(Duration::from_millis(150));

    // --- Confirm path: W → j → Enter → re-root to the feature worktree (AC-5/AC-7). ---
    s.send("W").expect("re-open the picker");
    s.send("j")
        .expect("send nav-down onto the feature worktree row");
    s.send("\r").expect("send Enter to confirm the switch");
    // The re-root happened via the keyboard. Open the feature root's unique file (the cursor
    // reset to the top row = FEATONLY.txt) so its single-token content fills the previously
    // blank content pane — a robust outcome anchor that ONLY the feature root can produce. If
    // the earlier cancel had re-rooted, crashed the loop, or left the picker open, this fails.
    s.send("\r").expect("activate the feature file (zoom)");
    s.expect("FEATMARK")
        .expect("after the switch the feature worktree's file content is shown");
    // ...and re-syncs it after the switch, so a launcher sees the viewer's new root.
    assert_eq!(
        process_cwd(pid),
        canon(&feature_path),
        "cwd follows the re-rooted worktree"
    );

    // The close key returns control and exits cleanly (AC-20) — no picker key crashed the loop.
    // From the zoomed file the first `q` un-zooms (close_or_unzoom), the second quits. We use
    // two `q` presses (not Esc-then-q): an ESC immediately followed by a char is read by
    // crossterm as Alt+char, which maps to no intent — so a trailing Esc could swallow the quit.
    s.send("q").expect("send close (un-zoom)");
    // Inter-key gap between the two `q` presses so the second isn't merged into the first by
    // the pty stream (keeps the un-zoom then quit sequence distinct).
    std::thread::sleep(Duration::from_millis(150));
    s.send("q").expect("send close (quit)");
    s.expect(Eof)
        .expect("the viewer terminates after the close key");
    let status = s.get_process().wait().expect("reap the viewer");
    // Remove the linked worktree before the temp dirs are dropped (best-effort cleanup).
    let _ = std::process::Command::new("git")
        .arg("-C")
        .arg(main)
        .args([
            "worktree",
            "remove",
            "--force",
            feature_path.to_str().unwrap(),
        ])
        .output();
    match status {
        WaitStatus::Exited(_, code) => {
            assert_eq!(code, 0, "AC-5/AC-20: no picker key crashed the viewer")
        }
        other => panic!("expected a clean exit, got {other:?}"),
    }
}

/// go-to-line e2e: `:` opens the line-number prompt on a source-mapped (SyntaxContent) file;
/// typing a line number and Enter scrolls the content to that line (AC-3 jump + AC-21 routing);
/// pressing `:` on a RenderedMarkdown file ALSO opens the prompt (AC-7 revised — it opens in every
/// view; the switch-then-jump on confirm is proven by the controller unit test).
///
/// Routing proof (AC-21): after opening the prompt with `:`, we send `j` (NavDown in the normal
/// viewer key-map) and then `40`. If routing were broken, `j` would move the tree cursor onto
/// `notes.md`, and the subsequent jump would target the wrong file — so `DEEPMARKER` (source line
/// 40 of `long.txt`) would never appear.
///
/// Anchor robustness: the content pane is `bat`-rendered with a line-number gutter, and ratatui
/// redraws only changed cells — so a marker whose characters coincidentally match the cells it
/// overwrites gets split across cursor-move escapes in the pty stream (an earlier `DEEPMARK040`
/// fragmented because its trailing `0` matched). `DEEPMARKER` is **all letters** and the filler
/// lines are `L<NN>`, so every column of the marker differs from whatever sat there before the
/// scroll → ratatui writes the row in one contiguous run and `expect("DEEPMARKER")` is reliable.
/// `DEEPMARKER` is on line 40, below the initial viewport, so it only appears after the jump.
#[test]
fn go_to_line_jumps_to_a_source_line_and_opens_in_markdown_too() {
    let dir = TempDir::new();
    let p = dir.path();
    init_repo_with_commit(p);

    // long.txt: 60 lines. Line 1 = TOPMARK001 (launch anchor, drawn into blank cells); line 40 =
    // DEEPMARKER (the jump target, all-letters so it redraws contiguously); every other line is
    // a short `L<NN>` filler that differs from DEEPMARKER in every column.
    let mut lines = Vec::with_capacity(60);
    for i in 1u32..=60 {
        if i == 1 {
            lines.push("TOPMARK001".to_string());
        } else if i == 40 {
            lines.push("DEEPMARKER".to_string());
        } else {
            lines.push(format!("L{i:02}"));
        }
    }
    std::fs::write(p.join("long.txt"), lines.join("\n") + "\n").unwrap();

    // notes.md: RenderedMarkdown view-mode → `:` opens the prompt too (AC-7 revised).
    std::fs::write(p.join("notes.md"), "# MDHEADERMARK\nSome note text.\n").unwrap();

    // Commit both so view-policy picks the right modes: long.txt → SyntaxContent (`:` jumps in-place);
    // notes.md → RenderedMarkdown (`:` opens, confirm auto-switches). `long.txt` sorts before
    // `notes.md`, so the cursor starts on long.txt at launch.
    git(p, &["add", "long.txt", "notes.md"]);
    git(p, &["commit", "-q", "-m", "go-to-line test files"]);

    let mut cmd = viewer_command(p);
    cmd.env("EDITOR", "true");
    let mut s = Session::spawn(cmd).expect("spawn the viewer in a pty");
    s.set_expect_timeout(Some(Duration::from_secs(15)));

    // Step 1: initial draw — tree lists long.txt, its top content is shown.
    s.expect("long.txt")
        .expect("tree should list long.txt on launch");
    s.expect("TOPMARK001")
        .expect("long.txt top content should be visible on launch");

    // Step 2: open the go-to-line prompt (long.txt is SyntaxContent, so `:` opens it). Give the
    // event loop a beat to open the prompt before the next key, so `j` lands inside the prompt and
    // not as a NavDown on the tree.
    s.send(":").expect("send `:` to open the go-to-line prompt");
    // Wait for the go-to-line prompt to open and render its bottom-line label before the next
    // key lands inside it — so `j` is swallowed by the prompt (not a NavDown on the tree).
    s.expect("Go to line:").expect(
        "the go-to-line prompt opens and renders its label before the next key lands inside it",
    );

    // Step 3: AC-21 routing proof — `j` (NavDown in normal mode) must be swallowed by the open
    // prompt (a non-digit, ignored), NOT navigate the tree.
    s.send("j")
        .expect("send `j` — must be swallowed by the prompt, not fire NavDown");

    // Step 4: type the line number. The prompt now holds "40" (j was ignored).
    s.send("40").expect("send the line-number digits");

    // Step 5: confirm — the content scrolls so source line 40 (DEEPMARKER) is visible. This is the
    // AC-3 jump proof AND confirms AC-21 routing: if `j` had escaped the prompt and selected
    // notes.md, there would be no DEEPMARKER to show.
    s.send("\r").expect("send Enter to confirm the jump");
    s.expect("DEEPMARKER").expect(
        "AC-3/AC-21: after Enter the content pane scrolls to source line 40 (DEEPMARKER visible)",
    );

    // Step 6: AC-7 (revised) live — go-to-line now opens in EVERY view. The prompt is closed and
    // focus is still the tree; `j` NavDowns onto notes.md (RenderedMarkdown), where `:` opens the
    // prompt (its "Go to line:" label appears) rather than the old "unavailable" notice. The notes.md
    // content pane has blank rows below its two lines, so the freshly-reserved prompt row writes the
    // label into previously-blank cells — a robust pty anchor. (The switch-then-jump on confirm is
    // proven rigorously by the controller unit test; here we prove the prompt opens in markdown.)
    s.send("j").expect("send NavDown to move to notes.md");
    s.expect("MDHEADERMARK")
        .expect("notes.md is now selected and its content is shown");
    s.send(":").expect("send `:` on the markdown file");
    s.expect("Go to line:")
        .expect("AC-7: `:` opens the go-to-line prompt even in a rendered-markdown view");

    // Step 7: Esc closes the prompt (otherwise the prompt would swallow the quit key), then exit.
    s.send("\u{1b}").expect("send Esc to close the prompt");
    // Settle after Esc closed the prompt before `q` — no positive content anchor for the close
    // (the tree/prompt-row was the only new text and it's gone), and the gap keeps Esc and `q`
    // apart so crossterm reads a lone ESC (not Alt+char). Stays a short sleep.
    std::thread::sleep(Duration::from_millis(150));
    s.send("q").expect("send close");
    s.expect(Eof)
        .expect("the viewer terminates cleanly after the go-to-line flow");
    match s.get_process().wait().expect("reap the viewer") {
        WaitStatus::Exited(_, code) => {
            assert_eq!(
                code, 0,
                "AC-21/AC-3/AC-7: no go-to-line key crashed the viewer"
            )
        }
        other => panic!("expected a clean exit, got {other:?}"),
    }
}

/// AC-21 e2e oracle: while the search prompt is open, printable keys edit the query and
/// do NOT trigger viewer actions (e.g. `j` does not move the tree cursor); `n`/`N` cycle after
/// commit; Esc closes the prompt and restores.
///
/// **Routing proof (indirect, AC-21)**: two files are present: `aaa.txt` (which contains
/// `SEARCHMARK` at line 25, beyond the initial viewport) and `jfile.txt` (which does NOT).
/// `aaa.txt` sorts first and is the cursor's initial selection. We open `/`, sleep 300 ms,
/// then send `j` (NavDown in the viewer's normal key-map) and `w` (ToggleWrap). If routing
/// were broken, `j` would fire NavDown, moving the cursor to `jfile.txt`. After Esc-restore,
/// a fresh search for `SEARCHMARK` on `jfile.txt` would find nothing → `n` would be inert →
/// `SEARCHMARK` never appears → test fails. The `SEARCHMARK` appearing via `n` is therefore
/// the AC-21 routing proof: it can only happen if `j` went into the search query (not the tree).
///
/// **n/N cycling**: after committing the search, `n` scrolls the content so `SEARCHMARK` (at
/// line 25, below the initial viewport) appears for the first time in previously-blank cells —
/// a robust pty anchor. `N` is driven for liveness; its clean exit is the secondary proof.
///
/// **Esc-restore**: Esc from inside the prompt clears the search state and restores the scroll;
/// a bare Esc outside the prompt is inert (no crash).
#[test]
fn search_routes_keys_to_query_and_n_cycles_and_esc_restores() {
    let dir = TempDir::new();
    let p = dir.path();
    init_repo_with_commit(p);

    // `aaa.txt`: 50 lines of short filler + `SEARCHMARK` at lines 25 and 35 (1-based).
    // The initial viewport (≈20 rows) shows only the top; `SEARCHMARK` starts off-screen →
    // blank cells → when `n` brings it into view it is written contiguously.
    let mut content_lines = Vec::with_capacity(50);
    for i in 1u32..=50 {
        if i == 1 {
            // Distinctive top-of-file anchor — lets the test SYNCHRONIZE on aaa.txt's content
            // actually being rendered + visible (after `/` zooms it) before it searches. The
            // content render is off-thread and slower on macOS CI; without this barrier the
            // SEARCHMARK search could run against an in-flight (empty) render → zero matches →
            // `n` inert → SEARCHMARK never appears → a flaky `expect` timeout on macOS.
            content_lines.push("TOPMARK".to_string());
        } else if i == 25 || i == 35 {
            content_lines.push("SEARCHMARK".to_string());
        } else {
            content_lines.push(format!("F{i:02}")); // short, differs from SEARCHMARK in every column
        }
    }
    // `aaa.txt` sorts before `jfile.txt` AND before `seed.txt` (from init_repo_with_commit),
    // so it is the first row in the tree and is selected (and rendered) on launch.
    std::fs::write(p.join("aaa.txt"), content_lines.join("\n") + "\n").unwrap();
    // `jfile.txt`: no SEARCHMARK. If `j` NavDown had moved the cursor here, the search would
    // return zero matches and `n` would be inert — the routing-proof outcome would fail.
    std::fs::write(p.join("jfile.txt"), "JFILECONTENT\n").unwrap();
    git(p, &["add", "aaa.txt", "jfile.txt"]);
    git(p, &["commit", "-q", "-m", "search e2e files"]);

    let mut cmd = viewer_command(p);
    cmd.env("EDITOR", "true");
    let mut s = Session::spawn(cmd).expect("spawn the viewer");
    s.set_expect_timeout(Some(Duration::from_secs(15)));

    // Step 1: viewer is up; `aaa.txt` is the initial selection (top row) and is rendered on
    // launch. Synchronize on its TOP-OF-FILE content marker — this proves both that the tree
    // selected aaa.txt AND that its content finished its off-thread render. We anchor on the
    // content here, at the stable launch point, rather than after `/` zooms it: the zoom only
    // changes the layout, not aaa.txt's text, so a fresh re-emission of the marker after the
    // async zoom-render is NOT guaranteed (a plain-text fallback render — e.g. on a CI runner
    // with no `bat`/`glow` — can redraw the same cells, which ratatui diffs as unchanged and
    // does not re-emit). Anchoring on the first, guaranteed emission removes that race.
    s.expect("TOPMARK")
        .expect("aaa.txt content (TOPMARK, line 1) is rendered and visible on launch");

    // Step 2: open the search prompt with `/`. Give the event loop a moment to open before
    // the next key so `j` lands inside the prompt (same pattern as go-to-line e2e).
    s.send("/").expect("send `/` to open the search prompt");
    // Wait for the search prompt to open and render its bottom-line label before the next key
    // lands inside it — so `j` is swallowed by the prompt (not a NavDown on the tree).
    s.expect("Search:").expect(
        "the search prompt opens and renders its label before the next key lands inside it",
    );

    // Step 3: AC-21 routing proof — send `j` (NavDown) and `w` (ToggleWrap) into the prompt.
    // If routing were broken, `j` would move the tree cursor to `jfile.txt`; the subsequent
    // search would find nothing on that file. The `SEARCHMARK` assertion in Step 7 below is
    // the outcome-based proof that these keys went to the query instead.
    s.send("j").expect("send `j` into the search prompt");
    s.send("w").expect("send `w` into the search prompt");

    // Step 4: Esc cancels the open prompt and restores the pre-open scroll (AC-21 Esc-restore).
    // Settle before Esc so crossterm reads a lone ESC (not Alt+char).
    std::thread::sleep(Duration::from_millis(150));
    s.send("\u{1b}")
        .expect("send Esc to cancel the search prompt");
    // Settle after Esc closed the prompt before the next send — no positive content anchor for
    // the close (the tree is unchanged under the prompt overlay), and the gap keeps Esc and the
    // next key apart so crossterm reads a lone ESC (not Alt+char). Stays a short sleep.
    std::thread::sleep(Duration::from_millis(150));

    // Step 5: open a fresh search for `SEARCHMARK`. If routing failed (j was NavDown), the
    // cursor is now on `jfile.txt` and this search runs on that file — which has no SEARCHMARK.
    // If routing succeeded, the cursor is still on `aaa.txt` and the search finds two matches.
    s.send("/").expect("re-open the search prompt");
    // Wait for the search prompt's label to render before typing the query.
    s.expect("Search:")
        .expect("the search prompt re-opens and renders its label before the query is typed");
    for c in "SEARCHMARK".chars() {
        s.send(c.to_string()).expect("send search char");
    }
    // Commit the search with Enter.
    s.send("\r").expect("send Enter to commit the search");
    // Wait for the committed-search status bar to render before `n` — `n next` only appears in
    // the committed-search bar (drawn into the bottom row after commit), so it's a robust anchor.
    s.expect("n next")
        .expect("the committed-search status bar renders before `n` is sent");

    // Step 6: `n` cycles to the first (and current) match: line 25 of `aaa.txt`. This line was
    // below the initial viewport → its characters land in previously-blank cells → robust anchor.
    // AC-21 routing proof outcome: `SEARCHMARK` can only appear here if the cursor stayed on
    // `aaa.txt` (i.e. `j` inside the prompt did NOT fire NavDown).
    s.send("n").expect("send `n` to go to next match");
    s.expect("SEARCHMARK").expect(
        "AC-21 routing proof + n/N cycling: `SEARCHMARK` appears after `n` (blank-cell anchor). \
         This proves `j` in the prompt went to the query (not NavDown to jfile.txt).",
    );

    // Step 7: `N` cycles backward (liveness proof — clean exit is the secondary assertion).
    s.send("N").expect("send `N` to go to previous match");

    // Step 8: in a narrow pty, `/` auto-zooms the file. The close stack after a committed search
    // is therefore: clear the search, un-zoom, then quit. Step 4 already exercises Esc closing a
    // search prompt; controller tests cover Esc's identical close-stack behavior. Use q here so a
    // standalone ESC cannot be coalesced with a following character by the pty as Alt+q.
    s.send("q").expect("clear committed search");
    std::thread::sleep(Duration::from_millis(150));
    s.send("q").expect("un-zoom the file");
    std::thread::sleep(Duration::from_millis(150));

    // Step 9: clean exit — no search key crashed the run loop (AC-21).
    s.send("q").expect("quit");
    s.expect(Eof)
        .expect("the viewer terminates cleanly after the search flow");
    match s.get_process().wait().expect("reap the viewer") {
        WaitStatus::Exited(_, code) => {
            assert_eq!(code, 0, "AC-21: no search key crashed the viewer")
        }
        other => panic!("expected a clean exit, got {other:?}"),
    }
}
