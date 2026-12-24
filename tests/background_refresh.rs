//! Git refreshes that run off the input thread (`set_background_refresh`): the input thread never
//! waits, at most one query runs for a root with one owed, and an answer that is no longer current is
//! dropped. So is a query that nobody waits for any more.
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

type StatusResult = (BTreeMap<PathBuf, Status>, BTreeMap<PathBuf, Status>);

/// Reads the state first and answers with it only once released, like a git that takes long.
struct HeldGit {
    now: Arc<Mutex<BTreeMap<PathBuf, Status>>>,
    hold: Arc<AtomicBool>,
    asked: Arc<AtomicUsize>,
    crash: Arc<AtomicBool>,
    entered: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
    given_up: Arc<AtomicUsize>,
    /// The repository whose HEAD is asked for, and how often that happened.
    root: PathBuf,
    heads: Arc<AtomicUsize>,
    /// Whether that question has an answer while git is held.
    head_available: bool,
    /// Whether it has none at all.
    headless: Arc<AtomicBool>,
    held: AtomicBool,
}

impl HeldGit {
    fn state_unless(&self, give_up: &dyn Fn() -> bool) -> Option<BTreeMap<PathBuf, Status>> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        assert!(!self.crash.load(Ordering::SeqCst), "this query crashes");
        let answer = self.now.lock().unwrap().clone();
        if self.hold.load(Ordering::SeqCst) {
            self.held.store(true, Ordering::SeqCst);
            self.entered.send(()).expect("the test watches");
            while self.release.lock().unwrap().try_recv() == Err(mpsc::TryRecvError::Empty) {
                if give_up() {
                    self.given_up.fetch_add(1, Ordering::SeqCst);
                    return None;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            self.held.store(false, Ordering::SeqCst);
        }
        Some(answer)
    }
}

impl GitService for HeldGit {
    fn head_unless(&self, _: &dyn Fn() -> bool) -> Option<(Option<String>, Option<String>)> {
        self.heads.fetch_add(1, Ordering::SeqCst);
        // Plain git: the viewer's own way in has a time limit that a busy machine can exceed.
        let head = || {
            let args = ["rev-parse", "HEAD", "--abbrev-ref", "HEAD"];
            let git = std::process::Command::new("git")
                .args(args)
                .current_dir(&self.root)
                .output();
            let said = String::from_utf8(git.unwrap().stdout).unwrap();
            let mut lines = said.lines().map(str::to_owned);
            let commit = lines.next();
            (lines.next(), commit)
        };
        let has_answer = self.head_available || !self.held.load(Ordering::SeqCst);
        (has_answer && !self.headless.load(Ordering::SeqCst)).then(head)
    }
    fn refresh_unless(&self, _: Baseline, give_up: &dyn Fn() -> bool) -> Option<StatusResult> {
        self.state_unless(give_up)
            .map(|state| (state.clone(), state))
    }
    fn status(&self) -> BTreeMap<PathBuf, Status> {
        self.state_unless(&|| false).unwrap()
    }
    fn changed_set(&self, _: Baseline) -> BTreeMap<PathBuf, Status> {
        self.now.lock().unwrap().clone()
    }
    fn refresh(&self, _: Baseline) -> StatusResult {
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

/// Shows the file as it is.
struct AsItIs;
impl ContentProvider for AsItIs {
    fn render(&self, path: &Path, _: ViewMode, _: Option<&str>) -> RenderResult {
        RenderResult {
            content: Text::raw(std::fs::read_to_string(path).unwrap()),
            notices: Vec::new(),
            source: None,
        }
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
    given_up: Arc<AtomicUsize>,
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
        let given_up = Arc::<AtomicUsize>::default();
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let git: Arc<dyn GitService> = Arc::new(HeldGit {
            now: Arc::clone(&now),
            hold: Arc::clone(&hold),
            asked: Arc::clone(&asked),
            crash: Arc::clone(&crash),
            entered: entered_tx,
            release: Mutex::new(release_rx),
            given_up: Arc::clone(&given_up),
            root: dir.path().to_path_buf(),
            heads: Arc::clone(&heads),
            head_available: true,
            headless: Arc::default(),
            held: AtomicBool::new(false),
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
            given_up,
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

    /// The query that was held has ended, without having been released.
    fn git_is_given_up(&self) {
        let deadline = Instant::now() + PATIENCE;
        while self.given_up.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "git still runs for nobody");
            std::thread::sleep(Duration::from_millis(1));
        }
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
    let notice = "Git did not answer; refresh to ask again";
    assert_eq!(session.ctrl.action_notice(), Some(notice));
    assert_eq!(session.marker("a.rs"), None);

    session.crash.store(false, Ordering::SeqCst);
    session.ctrl.handle_focus_gained();
    session.until("a.rs Diff");
}

/// Moving through files costs no git process and no wait for one, whatever git is doing.
#[test]
fn a_preview_never_asks_git_for_its_branch() {
    let mut session = Session::new();
    session.hold_git();
    session.ctrl.handle_focus_gained();
    session.git_is_running();
    let heads = session.heads.load(Ordering::SeqCst);
    for (step, name) in [(Intent::NavDown, "b.rs"), (Intent::NavUp, "a.rs")] {
        session.ctrl.handle(step);
        let deadline = Instant::now() + PATIENCE;
        while !session.shown().contains(name) {
            session.ctrl.poll();
            assert!(Instant::now() < deadline, "{name} never came");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert_eq!(session.heads.load(Ordering::SeqCst), heads);
    assert!(session.ctrl.status_refresh_pending());
}

/// The way past a git that hangs: `r` and the editor's return stop it and ask anew. Nothing releases
/// the held query here, so one that was waited for would never let the new state through.
#[test]
fn a_query_that_hangs_is_replaced_on_request() {
    for key in [Intent::Refresh, Intent::OpenInEditor] {
        let mut session = Session::new();
        session.hold_git();
        session.ctrl.handle_focus_gained();
        session.git_is_running();
        session.ctrl.handle_focus_gained();
        assert_eq!(session.given_up.load(Ordering::SeqCst), 0, "focus waits");

        session.hold.store(false, Ordering::SeqCst);
        session.change("a.rs");
        session.ctrl.handle(key);
        session.until("a.rs Diff");
        assert_eq!(session.marker("a.rs"), Some(Status::Modified));
        session.git_is_given_up();
    }
}

/// The other worktree's status must not wait for a git that is still busy with the one before.
#[test]
fn a_worktree_switch_does_not_wait_for_the_query_before_it() {
    for noted in [false, true] {
        let mut session = Session::new();
        session.hold_git();
        session.ctrl.handle_focus_gained();
        session.git_is_running();
        session.hold.store(false, Ordering::SeqCst); // for later queries: this one stays held
        session.ctrl.handle(Intent::PinPreview); // waits for the branch, which nobody will name now
        if noted {
            session.ctrl.apply_confirm_discard(false);
            let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
            session.ctrl.handle(Intent::AddAnnotation);
            let text = key(KeyCode::Char('n'));
            session.ctrl.handle_annotation_editor_key(text);
            session
                .ctrl
                .handle_annotation_editor_key(key(KeyCode::Enter));
        }
        let other = TempDir::new();
        std::fs::write(other.path().join("z.rs"), "x\n").unwrap();
        common::git(other.path(), &["init", "-q"]);
        session.change("z.rs");
        session.ctrl.re_root(other.path());
        session.until("z.rs Diff");
        assert_eq!(session.marker("z.rs"), Some(Status::Modified));
        assert!(session.ctrl.view_state().pinned.is_none());
        let notice = session.ctrl.action_notice().expect("both are said");
        assert!(notice.ends_with("Not pinned: git did not name the branch"));
        assert_eq!(
            notice.starts_with("Cleared 1 annotation"),
            noted,
            "{notice}"
        );
        session.git_is_given_up();
    }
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
    session.git_is_given_up();
    session.until("a.rs Diff");
    assert_eq!(session.marker("a.rs"), Some(Status::Modified));
}

/// A real repository with two branches, on `main` at first, and a git service that can be held.
struct OnBranches {
    ctrl: Controller,
    hold: Arc<AtomicBool>,
    crash: Arc<AtomicBool>,
    headless: Arc<AtomicBool>,
    git_is_running: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
    dir: TempDir,
}

const MAIN: &str = "main\n";

impl OnBranches {
    /// `a.rs` reads `on_feature` on the other branch, and is `status` in the working tree.
    fn new(on_feature: &str, status: Option<Status>, content: Box<dyn ContentProvider>) -> Self {
        Self::with_head(on_feature, status, content, true)
    }

    fn with_head(
        on_feature: &str,
        status: Option<Status>,
        content: Box<dyn ContentProvider>,
        head_available: bool,
    ) -> Self {
        let dir = TempDir::new();
        let git = |args: &[&str]| common::git(dir.path(), args);
        common::init_repo_with_commit(dir.path());
        git(&["branch", "-M", "main"]); // whatever this machine calls a first branch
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
        let (hold, crash) = (Arc::<AtomicBool>::default(), Arc::<AtomicBool>::default());
        let headless = Arc::<AtomicBool>::default();
        let now = status.map(|status| (PathBuf::from("a.rs"), status));
        let held: Arc<dyn GitService> = Arc::new(HeldGit {
            now: Arc::new(Mutex::new(now.into_iter().collect())),
            hold: Arc::clone(&hold),
            asked: Arc::default(),
            crash: Arc::clone(&crash),
            entered,
            release: Mutex::new(release_rx),
            given_up: Arc::default(),
            root: dir.path().to_path_buf(),
            heads: Arc::default(),
            head_available,
            headless: Arc::clone(&headless),
            held: AtomicBool::new(false),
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
            crash,
            headless,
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
        self.until_the_branch_is(BranchState::Named(branch.into()));
    }

    fn until_shown(&mut self, text: &str) {
        let deadline = Instant::now() + PATIENCE;
        while !self.ctrl.content().to_string().contains(text) {
            self.ctrl.poll();
            assert!(Instant::now() < deadline, "{text:?} never came");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn until_git_has_answered(&mut self) {
        let deadline = Instant::now() + PATIENCE;
        while self.ctrl.status_refresh_pending() {
            self.ctrl.poll();
            assert!(Instant::now() < deadline, "git's answer never came");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn until_the_branch_is(&mut self, branch: BranchState) {
        let deadline = Instant::now() + PATIENCE;
        while self.ctrl.active_document().map(|d| d.origin().branch()) != Some(&branch) {
            self.ctrl.poll();
            assert!(Instant::now() < deadline, "no file from {branch:?}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// After a checkout elsewhere a file is read again before git has said which branch this is now. A pin
/// of it keeps its name for good, so it waits for the right one.
#[test]
fn a_file_reloaded_before_git_answers_is_pinned_on_the_new_branch() {
    for key in [None, Some(Intent::Refresh)] {
        let mut repo = OnBranches::new("feature, longer\n", None, Box::new(AsItIs));
        common::git(repo.dir.path(), &["checkout", "-q", "feature"]);
        repo.refresh_with_git_held(key);
        repo.until_shown("feature, longer");
        assert!(
            repo.ctrl.status_refresh_pending(),
            "git has not answered yet"
        );
        repo.ctrl.handle(Intent::PinPreview);
        assert!(repo.ctrl.view_state().pinned.is_none(), "under what name?");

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

/// A file that is the same on both branches is not read again, and gets the other name with the answer.
#[test]
fn a_file_the_checkout_did_not_touch_gets_the_new_branch_with_the_answer() {
    let mut repo = OnBranches::new(MAIN, None, Box::new(Lines));
    common::git(repo.dir.path(), &["checkout", "-q", "feature"]);
    let renders = repo.ctrl.render_seq();
    repo.refocus_with_git_held();
    assert_eq!(repo.ctrl.render_seq(), renders);
    repo.release.send(()).unwrap();
    repo.until_the_file_is_from("feature");
    assert_eq!(repo.ctrl.render_seq(), renders);
}

/// Holds a render that begins while `closed`, until it is let through.
struct Gate {
    closed: Arc<AtomicBool>,
    entered: mpsc::Sender<()>,
    open: Mutex<mpsc::Receiver<()>>,
}

impl ContentProvider for Gate {
    fn render(&self, path: &Path, mode: ViewMode, diff: Option<&str>) -> RenderResult {
        if self.closed.load(Ordering::SeqCst) {
            self.entered.send(()).expect("the test watches");
            let _ = self.open.lock().unwrap().recv();
        }
        Lines.render(path, mode, diff)
    }
}

/// The test's side of a [`Gate`].
struct Renders {
    closed: Arc<AtomicBool>,
    entered: mpsc::Receiver<()>,
    open: mpsc::Sender<()>,
}

impl Renders {
    fn gate() -> (Self, Box<Gate>) {
        let closed = Arc::<AtomicBool>::default();
        let (entered_tx, entered) = mpsc::channel();
        let (open, open_rx) = mpsc::channel();
        let gate = Gate {
            closed: Arc::clone(&closed),
            entered: entered_tx,
            open: Mutex::new(open_rx),
        };
        let test = Self {
            closed,
            entered,
            open,
        };
        (test, Box::new(gate))
    }

    /// Do `what` starts a render, and hold that one.
    fn hold(&self, what: impl FnOnce()) {
        self.closed.store(true, Ordering::SeqCst);
        what();
        let busy = self.entered.recv_timeout(PATIENCE);
        busy.expect("the worker is rendering");
        self.closed.store(false, Ordering::SeqCst);
    }

    fn let_through(&self) {
        self.open.send(()).unwrap();
    }
}

/// A file still waiting for its turn when the checkout and the refresh happen is read after them.
#[test]
fn a_file_queued_before_the_checkout_gets_the_name_of_the_branch_it_is_read_on() {
    let (render, gate) = Renders::gate();
    let mut repo = OnBranches::new(MAIN, None, gate);
    render.hold(|| {
        repo.ctrl.handle(Intent::NavDown);
    });
    repo.ctrl.handle(Intent::NavUp);
    common::git(repo.dir.path(), &["checkout", "-q", "feature"]);
    let renders = repo.ctrl.render_seq();
    repo.refocus_with_git_held();
    assert_eq!(repo.ctrl.render_seq(), renders, "`a.rs` is still to come");
    repo.release.send(()).unwrap();
    repo.until_git_has_answered();
    assert!(repo.ctrl.active_document().is_none(), "still on `b.rs`");
    render.let_through();
    repo.until_the_file_is_from("feature");
    assert_eq!(repo.ctrl.render_seq(), renders);
}

/// A file written while its preview is on its way, just after git has answered. Nobody can tell which
/// branch the text that lands is from, so it is read once more.
#[test]
fn a_file_written_while_it_is_being_read_is_read_again() {
    let (render, gate) = Renders::gate();
    let mut repo = OnBranches::new(MAIN, None, gate);
    common::git(repo.dir.path(), &["checkout", "-q", "feature"]);
    repo.refocus_with_git_held();
    render.hold(|| {
        repo.ctrl.handle(Intent::NavDown);
    });
    repo.release.send(()).unwrap();
    repo.until_git_has_answered();
    std::fs::write(repo.dir.path().join("b.rs"), "written since\n").unwrap();
    let renders = repo.ctrl.render_seq();
    render.let_through();
    repo.until_the_file_is_from("feature");
    settle(&mut repo.ctrl);
    assert_eq!(repo.ctrl.render_seq(), renders + 1);
    repo.ctrl.handle(Intent::PinPreview);
    let pinned = repo.ctrl.view_state().pinned.expect("a pin").origin;
    let feature = BranchState::Named("feature".into());
    assert_eq!(pinned.unwrap().branch(), &feature);
    assert_eq!(repo.ctrl.render_seq(), renders + 1, "a pin renders nothing");
}

/// A checkout while a file is on its way that the viewer must not ask for again, because its lines are
/// to be selected. What lands may be the text of either branch, whatever it was when it was asked for.
#[test]
fn a_file_that_changed_with_the_branch_while_it_was_read_is_filed_under_neither() {
    let (render, gate) = Renders::gate();
    let mut repo = OnBranches::new("feature, longer\n", Some(Status::Modified), gate);
    repo.ctrl.handle(Intent::PinPreview);
    let pinned_on = |repo: &OnBranches| {
        let origin = repo.ctrl.view_state().pinned.expect("a pin").origin;
        origin.unwrap().branch().clone()
    };
    let main = pinned_on(&repo);
    render.hold(|| {
        repo.ctrl.enter_line_select_at_top(); // leaves the diff for the file
    });
    common::git(repo.dir.path(), &["checkout", "-q", "feature"]);
    repo.refocus_with_git_held();
    repo.release.send(()).unwrap();
    repo.until_git_has_answered();
    render.let_through();
    repo.until_the_branch_is(BranchState::Unknown);

    repo.ctrl.exit_line_select(); // now it can be read again
    let renders = repo.ctrl.render_seq();
    repo.ctrl.handle(Intent::PinPreview);
    let notice = "Cannot pin while preview is rendering";
    assert_eq!(repo.ctrl.action_notice(), Some(notice));
    assert_eq!(pinned_on(&repo), main, "the pin there was stays");
    assert_eq!(repo.ctrl.render_seq(), renders, "a pin renders nothing");
    repo.until_the_file_is_from("feature");
    repo.ctrl.handle(Intent::PinPreview);
    assert_eq!(pinned_on(&repo), BranchState::Named("feature".into()));
}

/// The same while lines of the file are being selected. They stay on screen, and once the selection is
/// closed the file is read again, so that it has a name and can be pinned.
#[test]
fn a_file_that_changed_with_the_branch_under_a_selection_is_read_again_after_it() {
    let mut repo = OnBranches::new("feature, longer\n", None, Box::new(AsItIs));
    repo.ctrl.enter_line_select_at_top();
    assert!(repo.ctrl.line_select_active());
    common::git(repo.dir.path(), &["checkout", "-q", "feature"]);
    let renders = repo.ctrl.render_seq();
    repo.refocus_with_git_held();
    repo.release.send(()).unwrap();
    repo.until_git_has_answered();
    assert_eq!(repo.ctrl.content().to_string(), "main", "being selected");
    assert_eq!(repo.ctrl.render_seq(), renders);

    repo.ctrl.exit_line_select();
    repo.until_the_file_is_from("feature");
    repo.until_shown("feature, longer");
    assert_eq!(repo.ctrl.render_seq(), renders + 1);
}

/// A log is written all the time. That does not keep it from being pinned on the branch it was read
/// on, unless it was read while git was being asked.
#[test]
fn a_file_that_changes_on_the_same_branch_can_be_pinned() {
    let mut repo = OnBranches::new(MAIN, None, Box::new(Lines));
    repo.refocus_with_git_held();
    repo.ctrl.handle(Intent::PinPreview);
    std::fs::write(repo.dir.path().join("a.rs"), "one line more\n").unwrap();
    repo.release.send(()).unwrap();
    repo.until_git_has_answered();
    let pinned = repo.ctrl.view_state().pinned.expect("a pin").origin;
    assert!(matches!(pinned.unwrap().branch(), BranchState::Named(_)));
}

/// To `feature` and back within one wait for git, with `p` pressed in between. Git then names the
/// branch the pin there is from, but the text `p` was pressed on is not from it.
#[test]
fn a_visit_to_another_branch_does_not_take_the_pin_away() {
    for pinned in [true, false] {
        let mut repo = OnBranches::new("feature, longer\n", None, Box::new(AsItIs));
        if pinned {
            repo.ctrl.handle(Intent::PinPreview);
        }
        common::git(repo.dir.path(), &["checkout", "-q", "feature"]);
        repo.refocus_with_git_held();
        repo.until_shown("feature, longer");
        repo.ctrl.handle(Intent::PinPreview);

        common::git(repo.dir.path(), &["checkout", "-q", "main"]);
        repo.ctrl.handle_focus_gained();
        repo.hold.store(false, Ordering::SeqCst);
        repo.release.send(()).unwrap();
        settle(&mut repo.ctrl);
        let view = repo.ctrl.view_state();
        assert_eq!(view.branch.as_deref(), Some("main"));
        let kept = view.pinned.map(|pin| pin.content.to_string());
        assert_eq!(kept.as_deref(), pinned.then_some("main"));
        let notice = "Not pinned: the preview has changed since";
        assert_eq!(repo.ctrl.action_notice(), Some(notice));
    }
}

/// `b` reads git at once and settles a waiting pin. When git does not list its filters in time then, it
/// has not said that there is no branch.
#[cfg(unix)]
#[test]
fn a_waiting_pin_is_not_filed_as_detached_when_git_is_slow() {
    let mut repo = OnBranches::new(MAIN, None, Box::new(Lines));
    repo.refocus_with_git_held();
    repo.ctrl.handle(Intent::PinPreview);
    let stuck = repo.dir.path().join(".git/stuck");
    let made = std::process::Command::new("mkfifo").arg(&stuck).status();
    assert!(made.unwrap().success());
    let include = ["config", "include.path", "stuck"];
    common::git(repo.dir.path(), &include);

    repo.hold.store(false, Ordering::SeqCst);
    repo.ctrl.handle(Intent::ToggleBaseline);
    assert!(repo.ctrl.view_state().pinned.is_none());
    let notice = "Not pinned: git did not name the branch";
    assert_eq!(repo.ctrl.action_notice(), Some(notice));
}

/// `p` pressed before git has named the branch, and what becomes of it. The pin there was stays until
/// then.
#[test]
fn a_waiting_pin_is_made_or_given_up_with_a_reason() {
    for end in ["again", "edited", "crash", "refused", "baseline"] {
        let mut repo = OnBranches::new(MAIN, None, Box::new(Lines));
        repo.ctrl.handle(Intent::PinPreview);
        let pinned_on = |repo: &OnBranches| {
            let origin = repo.ctrl.view_state().pinned.expect("a pin").origin;
            origin.unwrap().branch().clone()
        };
        let named = |name: &str| BranchState::Named(name.into());
        let main = pinned_on(&repo);
        common::git(repo.dir.path(), &["checkout", "-q", "feature"]);
        repo.refocus_with_git_held();
        let renders = repo.ctrl.render_seq();
        repo.ctrl.handle(Intent::PinPreview);
        assert_eq!(
            repo.ctrl.action_notice(),
            Some("Pins once git has named the branch")
        );
        assert_eq!(repo.ctrl.render_seq(), renders, "a pin renders nothing");
        assert_eq!(pinned_on(&repo), main);

        let (notice, branch) = match end {
            "again" => {
                repo.ctrl.handle(Intent::PinPreview);
                assert_eq!(repo.ctrl.action_notice(), Some("Not pinned"));
                repo.release.send(()).unwrap();
                (Some("Not pinned"), main)
            }
            "edited" => {
                std::fs::write(repo.dir.path().join("a.rs"), "edited\n").unwrap();
                repo.release.send(()).unwrap();
                (Some("Not pinned: the preview has changed since"), main)
            }
            "crash" => {
                repo.crash.store(true, Ordering::SeqCst);
                repo.ctrl.handle_focus_gained(); // asks again after this one
                repo.release.send(()).unwrap();
                (Some("Not pinned: git did not name the branch"), main)
            }
            "refused" => {
                repo.headless.store(true, Ordering::SeqCst);
                repo.release.send(()).unwrap();
                (Some("Not pinned: git did not name the branch"), main)
            }
            _ => {
                repo.hold.store(false, Ordering::SeqCst);
                repo.ctrl.handle(Intent::ToggleBaseline); // reads git at once
                let replaced = "Replaced pin (branch changed: main → feature)";
                (Some(replaced), named("feature"))
            }
        };
        settle(&mut repo.ctrl);
        assert_eq!(repo.ctrl.action_notice(), notice, "{end}");
        assert_eq!(pinned_on(&repo), branch, "{end}");
        if end == "crash" || end == "refused" {
            // Git is asked once more for the next try.
            repo.crash.store(false, Ordering::SeqCst);
            repo.headless.store(false, Ordering::SeqCst);
            repo.hold.store(false, Ordering::SeqCst);
            repo.ctrl.handle(Intent::PinPreview);
            settle(&mut repo.ctrl);
            assert_eq!(pinned_on(&repo), named("feature"));
        }
    }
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

#[test]
fn judge_drag_across_a_branch_only_refresh() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use herdr_file_viewer::presenter::geometry;
    use ratatui::layout::Rect;
    for change in [false, true] {
        let mut repo = OnBranches::new(MAIN, None, Box::new(Lines));
        if change {
            common::git(repo.dir.path(), &["checkout", "-q", "feature"]);
        }
        repo.refocus_with_git_held();
        let geom = geometry(Rect::new(0, 0, 120, 40), &repo.ctrl.view_state());
        let area = geom.content_inner.unwrap();
        repo.ctrl.set_pane_geometry(geom);
        let event = |kind, x: u16| MouseEvent {
            kind,
            column: area.x + x,
            row: area.y,
            modifiers: KeyModifiers::NONE,
        };
        repo.ctrl
            .handle_mouse(event(MouseEventKind::Down(MouseButton::Left), 0));
        repo.ctrl
            .handle_mouse(event(MouseEventKind::Drag(MouseButton::Left), 4));
        assert!(
            repo.ctrl.view_state().active.selection.is_some(),
            "selection was not set up"
        );
        let before = repo.ctrl.content().clone();
        repo.release.send(()).unwrap();
        settle(&mut repo.ctrl);
        assert_eq!(&before, repo.ctrl.content());
        eprintln!(
            "branch changed = {change}, highlighted after refresh = {}",
            repo.ctrl.view_state().active.selection.is_some()
        );
        assert!(
            repo.ctrl.view_state().active.selection.is_some(),
            "a branch-only update dropped the mouse selection"
        );
    }
}

/// Git has no answer about the branch while it is held, as when it hangs or takes long.
/// The status query stays on the gate while the real file is read and pinned.
fn pin_with_unknown_head(prior_pin: bool) {
    struct ReadFile;
    impl ContentProvider for ReadFile {
        fn render(&self, path: &Path, _: ViewMode, _: Option<&str>) -> RenderResult {
            RenderResult {
                content: Text::raw(std::fs::read_to_string(path).unwrap()),
                notices: vec![],
                source: None,
            }
        }
    }
    let mut repo = OnBranches::with_head("from feature\n", None, Box::new(ReadFile), false);
    if prior_pin {
        repo.ctrl.handle(Intent::PinPreview);
        assert!(repo.ctrl.view_state().pinned.is_some());
    }
    common::git(repo.dir.path(), &["checkout", "-q", "feature"]);
    repo.refocus_with_git_held();
    let deadline = Instant::now() + PATIENCE;
    while !repo.ctrl.content().to_string().contains("from feature") {
        repo.ctrl.poll();
        assert!(Instant::now() < deadline, "the file never appeared");
        std::thread::yield_now();
    }
    assert!(repo.ctrl.status_refresh_pending());
    repo.ctrl.handle(Intent::PinPreview);
    repo.release.send(()).unwrap();
    settle(&mut repo.ctrl);
    let view = repo.ctrl.view_state();
    assert_eq!(view.branch.as_deref(), Some("feature"));
    let pin = view
        .pinned
        .expect("a different branch must not toggle off the pin");
    assert_eq!(
        pin.origin.unwrap().branch(),
        &BranchState::Named("feature".into())
    );
    assert!(pin.content.to_string().contains("from feature"));
}
#[test]
fn judge_new_pin_after_branch_lookup_times_out() {
    pin_with_unknown_head(false);
}
#[test]
fn judge_existing_pin_after_branch_lookup_times_out() {
    pin_with_unknown_head(true);
}
