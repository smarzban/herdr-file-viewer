//! Git refreshes that run off the input thread (`set_background_refresh`): the input thread never
//! waits, at most one query runs for a root with one owed, and an answer that is no longer current is
//! dropped.
//! Git is held on a gate, so each ordering is forced rather than hoped for.

mod common;

use common::TempDir;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use herdr_file_viewer::controller::{
    Components, ContentProvider, Controller, EditorHandoff, EditorOutcome, GitService,
    RenderResult, RootProviders,
};
use herdr_file_viewer::git::{Baseline, Status};
use herdr_file_viewer::intent::Intent;
use herdr_file_viewer::preview::BranchState;
use herdr_file_viewer::view_policy::ViewMode;
use ratatui::text::Text;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(10);

/// Reads the state first and answers with it only once released, like a git that takes long.
struct HeldGit {
    now: Arc<Mutex<BTreeMap<PathBuf, Status>>>,
    hold: Arc<AtomicBool>,
    asked: Arc<AtomicUsize>,
    crash: Arc<AtomicBool>,
    entered: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
    /// The repository whose HEAD a preview may ask for, and how often one did.
    root: PathBuf,
    heads: Arc<AtomicUsize>,
}

impl GitService for HeldGit {
    /// However long git takes: the live service's time limit has no place in these tests.
    fn head_unless(&self, _: &dyn Fn() -> bool) -> Option<(Option<String>, Option<String>)> {
        self.heads.fetch_add(1, Ordering::SeqCst);
        assert!(!self.crash.load(Ordering::SeqCst), "this query crashes");
        Some(herdr_file_viewer::git::head_state(&self.root))
    }
    fn status(&self) -> BTreeMap<PathBuf, Status> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        assert!(!self.crash.load(Ordering::SeqCst), "this query crashes");
        let answer = self.now.lock().unwrap().clone();
        if self.hold.load(Ordering::SeqCst) {
            self.entered.send(()).expect("the test watches");
            let _ = self.release.lock().unwrap().recv();
        }
        answer
    }
    fn changed_set(&self, _: Baseline) -> BTreeMap<PathBuf, Status> {
        self.now.lock().unwrap().clone()
    }
    fn refresh(&self, _: Baseline) -> (BTreeMap<PathBuf, Status>, BTreeMap<PathBuf, Status>) {
        let status = self.status();
        (status.clone(), status)
    }
    fn diff(&self, _: &Path, _: Baseline, _: bool) -> String {
        "diff".into()
    }
    fn diff_directory(&self, _: &Path, _: Baseline) -> String {
        "diff".into()
    }
}

struct Lines;
impl ContentProvider for Lines {
    fn render(&self, path: &Path, mode: ViewMode, _: Option<&str>) -> RenderResult {
        let name = path.file_name().unwrap().to_string_lossy();
        let lines: Vec<String> = (1..=60)
            .map(|n| format!("{name} {mode:?} line {n}"))
            .collect();
        RenderResult {
            content: Text::raw(lines.join("\n")),
            notices: Vec::new(),
            source: Some(lines),
        }
    }
}

/// Comes back at once, having had the terminal.
struct QuickEditor;
impl EditorHandoff for QuickEditor {
    fn open(&mut self, _: &Path) -> EditorOutcome {
        EditorOutcome::TookOver
    }
}

struct Session {
    ctrl: Controller,
    now: Arc<Mutex<BTreeMap<PathBuf, Status>>>,
    hold: Arc<AtomicBool>,
    asked: Arc<AtomicUsize>,
    crash: Arc<AtomicBool>,
    entered: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
    heads: Arc<AtomicUsize>,
    dir: TempDir,
}

impl Session {
    /// Launched on `a.rs` and `b.rs`, both clean, with git answering at once until `hold_git`.
    fn new() -> Self {
        let dir = TempDir::new();
        for name in ["a.rs", "b.rs"] {
            std::fs::write(dir.path().join(name), "x\n").unwrap();
        }
        let now = Arc::new(Mutex::new(BTreeMap::new()));
        let (hold, asked) = (Arc::<AtomicBool>::default(), Arc::<AtomicUsize>::default());
        let (crash, heads) = (Arc::<AtomicBool>::default(), Arc::<AtomicUsize>::default());
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let git: Arc<dyn GitService> = Arc::new(HeldGit {
            now: Arc::clone(&now),
            hold: Arc::clone(&hold),
            asked: Arc::clone(&asked),
            crash: Arc::clone(&crash),
            entered: entered_tx,
            release: Mutex::new(release_rx),
            root: dir.path().to_path_buf(),
            heads: Arc::clone(&heads),
        });
        let components = Components {
            providers: Box::new(move |_| RootProviders {
                git: Arc::clone(&git),
                content: Box::new(Lines),
            }),
            editor: Box::new(QuickEditor),
            clipboard: Box::new(common::RecordingClipboard::default()),
            renderers: None,
        };
        let mut ctrl = Controller::new(
            common::resolved(dir.path().to_path_buf(), true),
            Baseline::Head,
            components,
        );
        ctrl.set_background_refresh(true);
        ctrl.set_content_viewport(80, 10);
        let mut session = Self {
            ctrl,
            now,
            hold,
            asked,
            crash,
            entered,
            release,
            heads,
            dir,
        };
        session.until("a.rs SyntaxContent");
        session
    }

    fn hold_git(&self) {
        self.hold.store(true, Ordering::SeqCst);
    }

    fn change(&self, name: &str) {
        self.now
            .lock()
            .unwrap()
            .insert(PathBuf::from(name), Status::Modified);
    }

    fn git_is_running(&self) {
        self.entered
            .recv_timeout(PATIENCE)
            .expect("a git query starts");
    }

    /// Poll until the preview shows `text` and nothing is owed.
    fn until(&mut self, text: &str) {
        let deadline = Instant::now() + PATIENCE;
        while self.ctrl.awaiting_worker() || !self.shown().contains(text) {
            self.ctrl.poll();
            assert!(
                Instant::now() < deadline,
                "{text:?} never came: {}",
                self.shown()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Open a line selection on the file on screen, which holds the preview.
    fn select_lines(&mut self) {
        let deadline = Instant::now() + PATIENCE;
        self.ctrl.enter_line_select_at_top();
        while !self.ctrl.line_select_active() {
            self.ctrl.poll();
            assert!(Instant::now() < deadline, "the line selection never opened");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Let the running query answer, and git answer at once from now on.
    fn release_git(&self) {
        self.hold.store(false, Ordering::SeqCst);
        self.release.send(()).unwrap();
    }

    fn shown(&self) -> String {
        self.ctrl.content().lines[0].to_string()
    }

    fn marker(&self, name: &str) -> Option<Status> {
        let nodes = self.ctrl.tree().visible_nodes();
        nodes
            .iter()
            .find(|n| n.path.ends_with(name))
            .unwrap()
            .status
    }
}

#[test]
fn focus_refresh_and_editor_return_do_not_wait_for_git() {
    for trigger in [None, Some(Intent::Refresh), Some(Intent::OpenInEditor)] {
        let mut session = Session::new();
        session.hold_git();
        session.change("b.rs");
        // Git answers only when released below, so returning at all proves nothing waited for it.
        match trigger {
            Some(intent) => session.ctrl.handle(intent),
            None => session.ctrl.handle_focus_gained(),
        };
        session.git_is_running();
        assert!(session.ctrl.status_refresh_pending());
        assert_eq!(session.marker("b.rs"), None, "not known yet");

        // The viewer stays usable meanwhile, on the state it had.
        session.ctrl.handle(Intent::NavDown);
        assert!(
            session
                .ctrl
                .tree()
                .selected()
                .unwrap()
                .path
                .ends_with("b.rs")
        );

        session.release_git();
        session.until("b.rs Diff");
        assert_eq!(session.marker("b.rs"), Some(Status::Modified));
    }
}

#[test]
fn an_answer_keeps_the_place_the_pin_and_the_note() {
    let mut session = Session::new();
    session.ctrl.handle(Intent::PinPreview);
    session.ctrl.scroll_to_line(20);
    let scroll = session.ctrl.content_scroll();
    session.hold_git();
    session.change("b.rs");
    session.ctrl.handle_focus_gained();
    session.git_is_running();
    let renders = session.ctrl.render_seq();
    session.ctrl.handle(Intent::AddAnnotation);
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    session.ctrl.handle_annotation_editor_key(key('n'));

    session.release_git();
    session.until("a.rs SyntaxContent");
    assert_eq!(session.marker("b.rs"), Some(Status::Modified));
    assert_eq!(session.ctrl.content_scroll(), scroll);
    assert_eq!(
        session.ctrl.render_seq(),
        renders,
        "the open file is the same"
    );
    assert!(session.ctrl.view_state().pinned.is_some());
    let note = session.ctrl.annotation_editor().expect("still being typed");
    assert_eq!(note.text(), "n");
}

/// Listings and files are read from disk, so what happened to them shows before git has answered.
#[test]
fn what_changed_on_disk_shows_without_waiting_for_git() {
    let mut session = Session::new();
    session.hold_git();
    let file = |name: &str| session.dir.path().join(name);
    std::fs::write(file("c.rs"), "x\n").unwrap();
    std::fs::remove_file(file("b.rs")).unwrap();
    std::fs::write(file("a.rs"), "edited\n").unwrap();
    let renders = session.ctrl.render_seq();
    session.ctrl.handle_focus_gained();
    session.git_is_running();
    let rows = |session: &Session| -> Vec<String> {
        let nodes = session.ctrl.tree().visible_nodes();
        nodes
            .iter()
            .map(|node| {
                node.path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    };
    assert_eq!(rows(&session), ["a.rs", "c.rs"]);
    assert_eq!(session.ctrl.render_seq(), renders + 1, "the edited file");

    // The selected file goes as well.
    std::fs::remove_file(session.dir.path().join("a.rs")).unwrap();
    session.ctrl.handle_focus_gained();
    assert_eq!(rows(&session), ["c.rs"]);
    session.release_git();
    session.until("c.rs SyntaxContent");
}

/// A query that crashes changes nothing, and the next refresh asks again.
#[test]
fn a_crashed_query_does_not_stop_later_ones() {
    let mut session = Session::new();
    session.change("a.rs");
    session.crash.store(true, Ordering::SeqCst);
    session.ctrl.handle_focus_gained();
    session.until("a.rs SyntaxContent");
    assert!(!session.ctrl.status_refresh_pending());
    assert_eq!(session.marker("a.rs"), None);

    session.crash.store(false, Ordering::SeqCst);
    session.ctrl.handle_focus_gained();
    session.until("a.rs Diff");
}

/// Nor does a crash while a preview asks for its branch: the file still shows, and so does the next.
#[test]
fn a_crashed_branch_question_does_not_stop_the_previews() {
    let mut session = Session::new();
    session.hold_git();
    session.ctrl.handle_focus_gained();
    session.git_is_running();
    session.crash.store(true, Ordering::SeqCst);
    session.ctrl.handle(Intent::NavDown);
    let deadline = Instant::now() + PATIENCE;
    while session.heads.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "the preview never asks");
        std::thread::sleep(Duration::from_millis(1));
    }
    session.release_git();
    session.until("b.rs SyntaxContent");
    session.ctrl.handle(Intent::NavUp);
    session.until("a.rs SyntaxContent");
}

/// A preview asks git for its branch only while an answer is on its way, so moving through files
/// costs no git process at any other time.
#[test]
fn a_preview_asks_for_its_branch_only_until_git_has_answered() {
    for end in ["answer", "crash", "baseline"] {
        let crash = end == "crash";
        let mut session = Session::new();
        let heads = Arc::clone(&session.heads);
        let look_at = |session: &mut Session, step, name: &str| {
            let before = heads.load(Ordering::SeqCst);
            session.ctrl.handle(step);
            let deadline = Instant::now() + PATIENCE;
            while !session.shown().contains(name) {
                session.ctrl.poll();
                assert!(Instant::now() < deadline, "{name} never came");
                std::thread::sleep(Duration::from_millis(1));
            }
            heads.load(Ordering::SeqCst) - before
        };
        assert_eq!(look_at(&mut session, Intent::NavDown, "b.rs"), 0);
        session.hold_git();
        session.crash.store(crash, Ordering::SeqCst);
        session.ctrl.handle_focus_gained();
        if !crash {
            session.git_is_running();
            assert_eq!(look_at(&mut session, Intent::NavUp, "a.rs"), 1);
        }
        match end {
            "answer" => session.release_git(),
            // Reads git at once and has no use for the answer any more.
            "baseline" => {
                session.hold.store(false, Ordering::SeqCst);
                session.ctrl.handle(Intent::ToggleBaseline);
            }
            _ => {}
        }
        settle(&mut session.ctrl);
        assert!(!session.ctrl.status_refresh_pending());
        let (step, name) = if crash {
            (Intent::NavUp, "a.rs")
        } else {
            (Intent::NavDown, "b.rs")
        };
        assert_eq!(look_at(&mut session, step, name), 0, "{end}");
    }
}

/// The other worktree's status must not wait for a git that is still busy with the one before.
#[test]
fn a_worktree_switch_does_not_wait_for_the_query_before_it() {
    let mut session = Session::new();
    session.hold_git();
    session.ctrl.handle_focus_gained();
    session.git_is_running();
    session.hold.store(false, Ordering::SeqCst); // for later queries: this one stays held
    let other = TempDir::new();
    std::fs::write(other.path().join("z.rs"), "x\n").unwrap();
    common::git(other.path(), &["init", "-q"]);
    session.change("z.rs");
    session.ctrl.re_root(other.path());
    session.until("z.rs Diff");
    assert_eq!(session.marker("z.rs"), Some(Status::Modified));
}

#[test]
fn refreshes_that_pile_up_ask_git_once_more_and_no_further() {
    let mut session = Session::new();
    session.hold_git();
    let launched = session.asked.load(Ordering::SeqCst);
    for _ in 0..8 {
        session.ctrl.handle_focus_gained();
    }
    session.git_is_running();
    // This change came after the running query read its state: only asking again can find it.
    session.change("a.rs");
    session.release_git();
    session.until("a.rs Diff");
    assert_eq!(
        session.asked.load(Ordering::SeqCst) - launched,
        2,
        "one ran, one was owed"
    );
}

/// Changed, then changed back before the first answer is in, with a newer refresh owed. The first
/// answer would turn the file into its diff and the second one back, each from the top.
#[test]
fn an_answer_overtaken_by_a_newer_refresh_changes_nothing() {
    let mut session = Session::new();
    session.ctrl.scroll_to_line(24);
    let scroll = session.ctrl.content_scroll();
    assert!(scroll > 0);
    let renders = session.ctrl.render_seq();
    session.hold_git();
    session.change("a.rs");
    session.ctrl.handle_focus_gained();
    session.git_is_running(); // it has read the change
    session.now.lock().unwrap().clear();
    session.ctrl.handle_focus_gained();
    session.release_git();
    session.until("a.rs SyntaxContent");
    assert_eq!(session.marker("a.rs"), None);
    assert_eq!(session.ctrl.content_scroll(), scroll);
    assert_eq!(session.ctrl.render_seq(), renders);
}

/// While refreshes keep overtaking git, nothing is applied and nothing piles up: one query runs, one
/// is owed. The first query that is left alone settles it.
#[test]
fn refreshes_that_keep_overtaking_git_settle_once_they_stop() {
    let mut session = Session::new();
    session.hold_git();
    session.change("a.rs");
    let (launched, renders) = (
        session.asked.load(Ordering::SeqCst),
        session.ctrl.render_seq(),
    );
    session.ctrl.handle_focus_gained();
    for round in 1..=5 {
        session.git_is_running();
        assert_eq!(session.asked.load(Ordering::SeqCst) - launched, round);
        session.ctrl.handle_focus_gained();
        session.ctrl.handle_focus_gained();
        session.release.send(()).unwrap();
        // The next query starts only from the poll that takes this answer.
        let deadline = Instant::now() + PATIENCE;
        while session.asked.load(Ordering::SeqCst) - launched == round {
            session.ctrl.poll();
            assert!(Instant::now() < deadline, "git is not asked again");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(session.marker("a.rs"), None, "round {round}");
        assert_eq!(session.ctrl.render_seq(), renders);
    }
    session.git_is_running();
    session.release.send(()).unwrap();
    session.until("a.rs Diff");
    assert_eq!(session.marker("a.rs"), Some(Status::Modified));
    assert_eq!(session.asked.load(Ordering::SeqCst) - launched, 6);
}

/// The answer stands for every request it was asked for. `r` needs the open file looked at again
/// once the line selection closes, and a focus-gain after it, which does not, must not undo that.
#[test]
fn a_focus_gain_does_not_undo_what_an_earlier_refresh_needs() {
    let mut session = Session::new();
    session.hold_git();
    session.ctrl.handle(Intent::Refresh);
    session.git_is_running();
    let deadline = Instant::now() + PATIENCE;
    while session.ctrl.active_document().is_none() {
        session.ctrl.poll();
        assert!(Instant::now() < deadline, "`r` never rendered");
        std::thread::sleep(Duration::from_millis(1));
    }
    session.select_lines();
    session.change("a.rs");
    session.ctrl.handle_focus_gained();
    session.release_git();
    session.until("a.rs SyntaxContent"); // the lines being selected stay
    assert_eq!(session.marker("a.rs"), Some(Status::Modified));
    session.ctrl.exit_line_select();
    session.until("a.rs Diff");
}

/// The same with the requests the other way round, the first one made under a selection.
#[test]
fn a_refresh_adds_what_it_needs_to_an_earlier_focus_gain() {
    let mut session = Session::new();
    session.hold_git();
    session.select_lines();
    session.ctrl.handle_focus_gained();
    session.git_is_running();
    session.ctrl.exit_line_select();
    session.change("a.rs");
    session.ctrl.handle(Intent::Refresh);
    let deadline = Instant::now() + PATIENCE;
    while session.ctrl.active_document().is_none() {
        session.ctrl.poll();
        assert!(Instant::now() < deadline, "`r` never rendered");
        std::thread::sleep(Duration::from_millis(1));
    }
    session.select_lines();
    session.release_git();
    session.until("a.rs SyntaxContent");
    session.ctrl.exit_line_select();
    session.until("a.rs Diff");
}

/// The selection there was at the focus-gain is closed and another one opened, all before git answers.
#[test]
fn a_second_selection_only_puts_off_what_the_answer_finds() {
    let mut session = Session::new();
    session.hold_git();
    session.change("a.rs");
    session.select_lines();
    session.ctrl.handle_focus_gained();
    session.git_is_running();
    session.ctrl.exit_line_select();
    session.select_lines();
    session.release_git();
    session.until("a.rs SyntaxContent"); // the lines being selected stay
    assert_eq!(session.marker("a.rs"), Some(Status::Modified));
    session.ctrl.exit_line_select();
    session.until("a.rs Diff");
}

/// A selection opened while git runs puts off the switch to the diff. It does not cancel it. And once
/// that is made, or not needed, closing a selection renders nothing.
#[test]
fn a_selection_opened_before_the_answer_puts_off_what_it_finds() {
    for changed in [true, false] {
        let mut session = Session::new();
        session.hold_git();
        if changed {
            session.change("a.rs");
        }
        session.ctrl.handle_focus_gained();
        session.git_is_running();
        session.select_lines();
        let renders = session.ctrl.render_seq();
        session.release_git();
        session.until("a.rs SyntaxContent");
        assert_eq!(session.marker("a.rs").is_some(), changed);
        session.ctrl.exit_line_select();
        session.ctrl.set_content_viewport(80, 10); // the next frame
        session.until(if changed {
            "a.rs Diff"
        } else {
            "a.rs SyntaxContent"
        });
        assert_eq!(session.ctrl.render_seq() - renders, u64::from(changed));
    }
}

/// A resize while lines are being selected waits until that ends. Git answering in between, with
/// nothing new about the file, must not make it be forgotten: the diff would keep the old width.
#[test]
fn an_answer_that_changes_nothing_does_not_undo_a_postponed_resize() {
    let mut session = Session::new();
    session.change("a.rs");
    session.ctrl.handle(Intent::ToggleStatusMode);
    session.ctrl.handle(Intent::Refresh);
    session.until("a.rs Diff");
    session.hold_git();
    session.ctrl.handle(Intent::Refresh);
    session.git_is_running();
    session.select_lines();
    let renders = session.ctrl.render_seq();
    session.ctrl.set_content_viewport(60, 10);
    session.release_git();
    session.until("a.rs Diff");
    assert!(!session.ctrl.status_refresh_pending(), "git has answered");
    assert_eq!(session.ctrl.render_seq(), renders, "held by the selection");
    session.ctrl.exit_line_select();
    session.ctrl.set_content_viewport(60, 10); // the next frame
    assert_eq!(session.ctrl.render_seq(), renders + 1);
}

#[test]
fn an_answer_older_than_a_baseline_switch_is_dropped() {
    let mut session = Session::new();
    session.hold_git();
    session.ctrl.handle_focus_gained();
    session.git_is_running(); // it has read "nothing changed"
    session.change("a.rs");
    session.hold.store(false, Ordering::SeqCst);
    session.ctrl.handle(Intent::ToggleBaseline); // reads the newer state
    assert_eq!(session.marker("a.rs"), Some(Status::Modified));
    assert!(
        !session.ctrl.status_refresh_pending(),
        "the old query is dropped"
    );
    let _ = session.release.send(()); // its answer has nowhere to go
    session.until("a.rs Diff");
    assert_eq!(session.marker("a.rs"), Some(Status::Modified));
}

/// A real repository with two branches, on `main` at first, and a git service that can be held.
struct OnBranches {
    ctrl: Controller,
    hold: Arc<AtomicBool>,
    git_is_running: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
    dir: TempDir,
}

const MAIN: &str = "main\n";

impl OnBranches {
    /// `a.rs` reads `on_feature` on the other branch, and is `status` in the working tree.
    fn new(on_feature: &str, status: Option<Status>, content: Box<dyn ContentProvider>) -> Self {
        let dir = TempDir::new();
        let git = |args: &[&str]| common::git(dir.path(), args);
        common::init_repo_with_commit(dir.path());
        std::fs::write(dir.path().join("a.rs"), MAIN).unwrap();
        std::fs::write(dir.path().join("b.rs"), MAIN).unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "a"]);
        git(&["checkout", "-q", "-b", "feature"]);
        std::fs::write(dir.path().join("a.rs"), on_feature).unwrap();
        git(&["commit", "-q", "--allow-empty", "-am", "b"]);
        git(&["checkout", "-q", "-"]);

        let (entered, git_is_running) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let hold = Arc::<AtomicBool>::default();
        let now = status.map(|status| (PathBuf::from("a.rs"), status));
        let held: Arc<dyn GitService> = Arc::new(HeldGit {
            now: Arc::new(Mutex::new(now.into_iter().collect())),
            hold: Arc::clone(&hold),
            asked: Arc::default(),
            crash: Arc::default(),
            entered,
            release: Mutex::new(release_rx),
            root: dir.path().to_path_buf(),
            heads: Arc::default(),
        });
        let content = Mutex::new(Some(content));
        let mut ctrl = Controller::new(
            common::resolved(dir.path().to_path_buf(), true),
            Baseline::Head,
            Components {
                providers: Box::new(move |_| RootProviders {
                    git: Arc::clone(&held),
                    content: content.lock().unwrap().take().expect("one root"),
                }),
                editor: Box::new(QuickEditor),
                clipboard: Box::new(common::RecordingClipboard::default()),
                renderers: None,
            },
        );
        ctrl.set_background_refresh(true);
        ctrl.set_content_viewport(80, 10);
        settle(&mut ctrl);
        assert!(ctrl.tree().selected().unwrap().path.ends_with("a.rs"));
        Self {
            ctrl,
            hold,
            git_is_running,
            release,
            dir,
        }
    }

    /// Refocus, with git reading its state and then holding on to the answer.
    fn refocus_with_git_held(&mut self) {
        self.refresh_with_git_held(None);
    }

    /// The same for a key, or for refocusing without one.
    fn refresh_with_git_held(&mut self, key: Option<Intent>) {
        self.hold.store(true, Ordering::SeqCst);
        match key {
            Some(intent) => self.ctrl.handle(intent),
            None => self.ctrl.handle_focus_gained(),
        };
        let running = self.git_is_running.recv_timeout(PATIENCE);
        running.expect("git is asked");
    }

    fn until_the_file_is_from(&mut self, branch: &str) {
        let branch = BranchState::Named(branch.into());
        let deadline = Instant::now() + PATIENCE;
        while self.ctrl.active_document().map(|d| d.origin().branch()) != Some(&branch) {
            self.ctrl.poll();
            assert!(Instant::now() < deadline, "no file from {branch:?}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// After a checkout elsewhere a file is read again before git has said which branch this is now. The
/// document names the right one all the same: a pin made of it meanwhile keeps that name for good.
#[test]
fn a_file_reloaded_before_git_answers_names_the_new_branch_and_so_does_its_pin() {
    for key in [None, Some(Intent::Refresh)] {
        let mut repo = OnBranches::new("feature, longer\n", None, Box::new(Lines));
        common::git(repo.dir.path(), &["checkout", "-q", "feature"]);
        repo.refresh_with_git_held(key);
        repo.until_the_file_is_from("feature");
        assert!(
            repo.ctrl.status_refresh_pending(),
            "git has not answered yet"
        );
        repo.ctrl.handle(Intent::PinPreview);

        // The file is what the viewer last read, however often it is looked at until git answers.
        let renders = repo.ctrl.render_seq();
        repo.ctrl.handle_focus_gained();
        repo.ctrl.handle_focus_gained();
        assert_eq!(repo.ctrl.render_seq(), renders);

        repo.hold.store(false, Ordering::SeqCst);
        repo.release.send(()).unwrap();
        settle(&mut repo.ctrl);
        let view = repo.ctrl.view_state();
        assert_eq!(view.branch.as_deref(), Some("feature"));
        assert_eq!(
            repo.ctrl.render_seq(),
            renders,
            "nothing was left to correct"
        );
        let pinned = view.pinned.expect("the pin stays").origin.unwrap();
        assert_eq!(pinned.branch(), &BranchState::Named("feature".into()));
        repo.ctrl.handle(Intent::PinPreview);
        assert!(
            repo.ctrl.view_state().pinned.is_none(),
            "it is the same file"
        );
    }
}

/// A file that is the same on both branches is not read again at first, as nothing about it tells
/// that the branch is another one. The answer does.
#[test]
fn a_file_the_checkout_did_not_touch_gets_the_new_branch_with_the_answer() {
    let mut repo = OnBranches::new(MAIN, None, Box::new(Lines));
    common::git(repo.dir.path(), &["checkout", "-q", "feature"]);
    let renders = repo.ctrl.render_seq();
    repo.refocus_with_git_held();
    assert_eq!(repo.ctrl.render_seq(), renders);
    repo.release.send(()).unwrap();
    repo.until_the_file_is_from("feature");
    assert_eq!(repo.ctrl.render_seq(), renders + 1);
}

/// A file still waiting for its turn when the checkout and the refresh happen is read after them.
#[test]
fn a_file_queued_before_the_checkout_names_the_branch_it_is_read_on() {
    /// Holds the worker on `b.rs` until released.
    struct HeldOnB(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>);
    impl ContentProvider for HeldOnB {
        fn render(&self, path: &Path, mode: ViewMode, diff: Option<&str>) -> RenderResult {
            if path.ends_with("b.rs") {
                self.0.send(()).expect("the test watches");
                let _ = self.1.lock().unwrap().recv();
            }
            Lines.render(path, mode, diff)
        }
    }
    let (entered, rendering_b) = mpsc::channel();
    let (finish_b, finished) = mpsc::channel();
    let content = Box::new(HeldOnB(entered, Mutex::new(finished)));
    let mut repo = OnBranches::new(MAIN, None, content);
    repo.ctrl.handle(Intent::NavDown);
    let busy = rendering_b.recv_timeout(PATIENCE);
    busy.expect("the worker is on `b.rs`");
    repo.ctrl.handle(Intent::NavUp);
    common::git(repo.dir.path(), &["checkout", "-q", "feature"]);
    let renders = repo.ctrl.render_seq();
    repo.refocus_with_git_held();
    assert_eq!(repo.ctrl.render_seq(), renders, "`a.rs` is still to come");
    finish_b.send(()).unwrap();
    repo.until_the_file_is_from("feature");
    assert!(repo.ctrl.status_refresh_pending());
    repo.release.send(()).unwrap();
}

/// A commit elsewhere can change what a diff is against and leave the file and its status alone.
#[test]
fn a_diff_is_read_again_when_the_answer_brings_a_new_commit() {
    let mut repo = OnBranches::new(MAIN, Some(Status::Modified), Box::new(Lines));
    assert_eq!(repo.ctrl.selected_view_mode(), Some(ViewMode::Diff));
    let git = ["commit", "-q", "--allow-empty", "-m", "elsewhere"];
    common::git(repo.dir.path(), &git);
    let renders = repo.ctrl.render_seq();
    for new in [1, 0] {
        repo.refocus_with_git_held();
        assert_eq!(repo.ctrl.render_seq() - renders, 1 - new);
        repo.release.send(()).unwrap();
        settle(&mut repo.ctrl);
        assert_eq!(repo.ctrl.render_seq() - renders, 1, "once per commit");
    }
}

fn settle(ctrl: &mut Controller) {
    let deadline = Instant::now() + PATIENCE;
    while ctrl.awaiting_worker() {
        ctrl.poll();
        assert!(Instant::now() < deadline, "never settled");
        std::thread::sleep(Duration::from_millis(1));
    }
}
