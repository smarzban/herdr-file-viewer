//! Git refreshes that run off the input thread (`set_background_refresh`): the input thread never
//! waits, at most one query runs with one owed, and an answer that is no longer current is dropped.
//! Git is held on a gate, so each ordering is forced rather than hoped for.

mod common;

use common::TempDir;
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
    entered: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl GitService for HeldGit {
    fn status(&self) -> BTreeMap<PathBuf, Status> {
        self.asked.fetch_add(1, Ordering::SeqCst);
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

struct NoEditor;
impl EditorHandoff for NoEditor {
    fn open(&mut self, _: &Path) -> EditorOutcome {
        EditorOutcome::NoTakeover
    }
}

struct Session {
    ctrl: Controller,
    now: Arc<Mutex<BTreeMap<PathBuf, Status>>>,
    hold: Arc<AtomicBool>,
    asked: Arc<AtomicUsize>,
    entered: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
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
        let (hold, asked) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
        );
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let git: Arc<dyn GitService> = Arc::new(HeldGit {
            now: Arc::clone(&now),
            hold: Arc::clone(&hold),
            asked: Arc::clone(&asked),
            entered: entered_tx,
            release: Mutex::new(release_rx),
        });
        let components = Components {
            providers: Box::new(move |_| RootProviders {
                git: Arc::clone(&git),
                content: Box::new(Lines),
            }),
            editor: Box::new(NoEditor),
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
            entered,
            release,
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
fn focus_and_refresh_return_while_git_is_still_running() {
    for by_key in [false, true] {
        let mut session = Session::new();
        session.hold_git();
        session.change("b.rs");
        // Git answers only when released below, so returning at all proves nothing waited for it.
        if by_key {
            session.ctrl.handle(Intent::Refresh);
        } else {
            session.ctrl.handle_focus_gained();
        }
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

        session.hold.store(false, Ordering::SeqCst);
        session.release.send(()).unwrap();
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

    session.release.send(()).unwrap();
    session.until("a.rs SyntaxContent");
    assert_eq!(session.marker("b.rs"), Some(Status::Modified));
    assert_eq!(session.ctrl.content_scroll(), scroll);
    assert_eq!(
        session.ctrl.render_seq(),
        renders,
        "the open file is the same"
    );
    assert!(session.ctrl.view_state().pinned.is_some());
}

#[test]
fn a_file_deleted_or_edited_meanwhile_shows_without_waiting_for_git() {
    let mut session = Session::new();
    session.hold_git();
    std::fs::remove_file(session.dir.path().join("a.rs")).unwrap();
    session.ctrl.handle_focus_gained();
    session.git_is_running();
    assert!(
        session
            .ctrl
            .tree()
            .selected()
            .unwrap()
            .path
            .ends_with("b.rs"),
        "the listing is read from disk, not from git"
    );
    session.release.send(()).unwrap();
    session.until("b.rs SyntaxContent");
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
    session.hold.store(false, Ordering::SeqCst);
    session.release.send(()).unwrap();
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
    session.hold.store(false, Ordering::SeqCst);
    session.release.send(()).unwrap();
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
    session.ctrl.enter_line_select_at_top();
    assert!(session.ctrl.line_select_active());
    session.change("a.rs");
    session.ctrl.handle_focus_gained();
    session.hold.store(false, Ordering::SeqCst);
    session.release.send(()).unwrap();
    session.until("a.rs SyntaxContent"); // the lines being selected stay
    assert_eq!(session.marker("a.rs"), Some(Status::Modified));
    session.ctrl.exit_line_select();
    session.until("a.rs Diff");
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
    session.ctrl.enter_line_select_at_top();
    let deadline = Instant::now() + PATIENCE;
    while !session.ctrl.line_select_active() {
        session.ctrl.poll();
        assert!(Instant::now() < deadline, "the line selection never opened");
        std::thread::sleep(Duration::from_millis(1));
    }
    let renders = session.ctrl.render_seq();
    session.ctrl.set_content_viewport(60, 10);
    session.hold.store(false, Ordering::SeqCst);
    session.release.send(()).unwrap();
    session.until("a.rs Diff");
    assert!(!session.ctrl.status_refresh_pending(), "git has answered");
    assert_eq!(session.ctrl.render_seq(), renders, "held by the selection");
    session.ctrl.exit_line_select();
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

/// After a checkout elsewhere a file is read again before git has said which branch this is now. The
/// document names the right one all the same: a pin made of it meanwhile keeps that name for good.
#[test]
fn a_file_reloaded_before_git_answers_names_the_new_branch_and_so_does_its_pin() {
    for by_key in [false, true] {
        let dir = TempDir::new();
        common::init_repo_with_commit(dir.path());
        std::fs::write(dir.path().join("a.rs"), "main\n").unwrap();
        common::git(dir.path(), &["add", "."]);
        common::git(dir.path(), &["commit", "-q", "-m", "a"]);
        common::git(dir.path(), &["checkout", "-q", "-b", "feature"]);
        std::fs::write(dir.path().join("a.rs"), "feature, longer\n").unwrap();
        common::git(dir.path(), &["commit", "-q", "-am", "b"]);
        common::git(dir.path(), &["checkout", "-q", "-"]);

        let (entered, git_is_running) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let hold = Arc::new(AtomicBool::new(false));
        let git: Arc<dyn GitService> = Arc::new(HeldGit {
            now: Arc::default(),
            hold: Arc::clone(&hold),
            asked: Arc::default(),
            entered,
            release: Mutex::new(release_rx),
        });
        let mut ctrl = Controller::new(
            common::resolved(dir.path().to_path_buf(), true),
            Baseline::Head,
            Components {
                providers: Box::new(move |_| RootProviders {
                    git: Arc::clone(&git),
                    content: Box::new(Lines),
                }),
                editor: Box::new(NoEditor),
                clipboard: Box::new(common::RecordingClipboard::default()),
                renderers: None,
            },
        );
        ctrl.set_background_refresh(true);
        ctrl.set_content_viewport(80, 10);
        settle(&mut ctrl);
        assert!(ctrl.tree().selected().unwrap().path.ends_with("a.rs"));

        common::git(dir.path(), &["checkout", "-q", "feature"]);
        hold.store(true, Ordering::SeqCst);
        if by_key {
            ctrl.handle(Intent::Refresh);
        } else {
            ctrl.handle_focus_gained();
        }
        git_is_running.recv_timeout(PATIENCE).expect("git is asked");
        let feature = BranchState::Named("feature".into());
        let deadline = Instant::now() + PATIENCE;
        while ctrl.active_document().map(|d| d.origin().branch()) != Some(&feature) {
            ctrl.poll();
            assert!(Instant::now() < deadline, "the file was not read again");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(ctrl.status_refresh_pending(), "git has not answered yet");
        ctrl.handle(Intent::PinPreview);
        let renders = ctrl.render_seq();

        release.send(()).unwrap();
        settle(&mut ctrl);
        assert_eq!(ctrl.view_state().branch.as_deref(), Some("feature"));
        assert_eq!(ctrl.render_seq(), renders, "nothing was left to correct");
        let pinned = ctrl.view_state().pinned.expect("the pin stays");
        assert_eq!(pinned.origin.unwrap().branch(), &feature);
        ctrl.handle(Intent::PinPreview);
        assert!(ctrl.view_state().pinned.is_none(), "it is the same file");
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
