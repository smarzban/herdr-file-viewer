//! Session Controller: off-thread rendering (AC-23). A select intent must dispatch
//! the (potentially slow) content render to a worker thread so `handle()` returns promptly
//! and never blocks input; the rendered content then arrives as a later effect, drained by
//! `poll()`. A deliberately slow renderer stub stands in for glow/delta/bat.

mod common;

use common::TempDir;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use herdr_file_viewer::controller::{
    Components, ContentProvider, Controller, DiffRenderMode, EditorHandoff, EditorOutcome,
    GitService, RenderResult, RootProviders,
};
use herdr_file_viewer::git::{Baseline, Status};
use herdr_file_viewer::intent::Intent;
use herdr_file_viewer::presenter::{Focus, PaneGeometry};
use herdr_file_viewer::preview::BranchState;
use herdr_file_viewer::view_policy::ViewMode;
use ratatui::layout::Rect;
use ratatui::text::Text;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The loading placeholder shown in the content pane while an off-thread render is in flight
///. Spelled with the ellipsis here so a change to the placeholder string in
/// `dispatch_render` is caught by the tests that assert it appears.
const LOADING_PLACEHOLDER: &str = "Rendering\u{2026}";

/// A renderer that sleeps before producing output — the stand-in for a slow external CLI.
struct SlowContent {
    delay: Duration,
}
impl ContentProvider for SlowContent {
    fn render(&self, path: &Path, _mode: ViewMode, _raw_diff: Option<&str>) -> RenderResult {
        std::thread::sleep(self.delay);
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        RenderResult {
            content: Text::raw(format!("rendered:{name}")),
            notices: Vec::new(),
            source: None,
        }
    }
}

/// A renderer whose every render blocks until the test releases it, and which reports when each
/// render has actually STARTED.
///
/// This is what makes the superseded-result race forceable instead of hoped for: the test can hold
/// a render open, dispatch a newer one behind it, then release the first so its result reaches
/// `poll` while a newer seq is current — the exact ordering `poll`'s `seq == latest_seq` guard
/// exists to reject, which no amount of sleeping can reliably produce.
struct GatedContent {
    started_tx: mpsc::Sender<String>,
    release_rx: Arc<Mutex<mpsc::Receiver<()>>>,
}
impl ContentProvider for GatedContent {
    fn render(&self, path: &Path, _mode: ViewMode, _raw_diff: Option<&str>) -> RenderResult {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        self.started_tx
            .send(name.clone())
            .expect("test observes render start");
        self.release_rx
            .lock()
            .expect("release gate")
            .recv()
            .expect("test releases the render");
        RenderResult {
            content: Text::raw(format!("rendered:{name}")),
            notices: Vec::new(),
            source: None,
        }
    }
}

/// AC-23 / the `seq == latest_seq` guard in `poll`: a render result that is SUPERSEDED before it
/// lands must be dropped, never applied.
///
/// The two end-to-end superseded-render tests below cannot prove this — their polling loop drains
/// the earlier result while waiting for the newest, so removing the guard does not fail them. This
/// one forces the ordering directly: `a.rs` is held mid-render while `b.rs` is dispatched behind
/// it, so when `a.rs` is released its result arrives carrying a stale seq. Verified to fail when
/// the guard is removed.
#[test]
fn a_result_superseded_before_it_lands_is_dropped_by_poll() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.rs"), "1\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "2\n").unwrap();

    let (started_tx, started_rx) = mpsc::channel::<String>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let components = Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::new(NoGit),
            content: Box::new(GatedContent {
                started_tx: started_tx.clone(),
                release_rx: Arc::clone(&release_rx),
            }),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        components,
    );

    // a.rs's render is now RUNNING and blocked inside the provider (observed, not assumed).
    assert_eq!(
        started_rx.recv().expect("a.rs render starts"),
        "a.rs",
        "the initial selection renders first"
    );

    // Dispatch b.rs behind it: `latest_seq` moves on while a.rs's result does not yet exist.
    ctrl.handle(Intent::NavDown);
    assert_eq!(
        flatten(ctrl.content()),
        LOADING_PLACEHOLDER,
        "precondition: b.rs is selected and still rendering"
    );

    // Release a.rs: its result is produced and sent NOW, carrying the superseded seq.
    release_tx.send(()).expect("release a.rs");
    // b.rs's render starting is proof the worker has finished sending a.rs's result — the ordered
    // worker takes the next job only after the previous one is sent. So the stale result is
    // already sitting in the channel, waiting for `poll`, with no sleeping involved.
    assert_eq!(
        started_rx.recv().expect("b.rs render starts"),
        "b.rs",
        "the worker moved on to b.rs, so a.rs's stale result has been sent"
    );

    ctrl.poll();
    assert_eq!(
        flatten(ctrl.content()),
        LOADING_PLACEHOLDER,
        "a superseded result must be DROPPED by poll, not applied to the newer selection"
    );

    // And the newest result still lands normally, so the guard drops stale work without breaking
    // the live path.
    release_tx.send(()).expect("release b.rs");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        ctrl.poll();
        if flatten(ctrl.content()) == "rendered:b.rs" {
            break;
        }
        assert!(Instant::now() < deadline, "b.rs never landed");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A renderer that panics only on `panic_file` and renders normally otherwise — so a test can
/// prove BOTH that a panic is contained (the panic file → placeholder) AND that the worker
/// survives it (a *different* file still renders real content afterwards, which can only arrive
/// if the worker thread lived through the panic).
struct PanicOnContent {
    panic_file: &'static str,
}
impl ContentProvider for PanicOnContent {
    fn render(&self, path: &Path, _mode: ViewMode, _raw_diff: Option<&str>) -> RenderResult {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name == self.panic_file {
            panic!("renderer blew up on {name}");
        }
        RenderResult {
            content: Text::raw(format!("rendered:{name}")),
            notices: Vec::new(),
            source: None,
        }
    }
}

struct NoGit;
impl GitService for NoGit {
    fn status(&self) -> BTreeMap<PathBuf, Status> {
        BTreeMap::new()
    }
    fn changed_set(&self, _: Baseline) -> BTreeMap<PathBuf, Status> {
        BTreeMap::new()
    }
    fn diff(&self, _: &Path, _: Baseline, _full: bool) -> String {
        String::new()
    }
    fn diff_directory(&self, _rel_dir: &Path, _baseline: Baseline) -> String {
        String::new()
    }
}

struct NoEditor;
impl EditorHandoff for NoEditor {
    fn open(&mut self, _: &Path) -> EditorOutcome {
        EditorOutcome::NoTakeover
    }
}

/// A Git stub that records the `full_context` flag of every `diff()` call (made on the render
/// worker thread) and reports one changed file — so a test can prove the FullDiff view asks
/// git for whole-file context rather than the compact hunks-only diff.
struct RecordingGit {
    changed: BTreeMap<PathBuf, Status>,
    diff_full_calls: Arc<Mutex<Vec<bool>>>,
}
impl GitService for RecordingGit {
    fn status(&self) -> BTreeMap<PathBuf, Status> {
        self.changed.clone()
    }
    fn changed_set(&self, _: Baseline) -> BTreeMap<PathBuf, Status> {
        self.changed.clone()
    }
    fn diff(&self, _: &Path, _: Baseline, full_context: bool) -> String {
        self.diff_full_calls.lock().unwrap().push(full_context);
        if full_context {
            "FULL".into()
        } else {
            "COMPACT".into()
        }
    }
    fn diff_directory(&self, _rel_dir: &Path, _baseline: Baseline) -> String {
        String::new()
    }
}

/// Records file + directory diff calls and the baseline each used — for status-mode proofs.
struct StatusModeGit {
    status: BTreeMap<PathBuf, Status>,
    file_diffs: Arc<Mutex<Vec<(PathBuf, Baseline)>>>,
    dir_diffs: Arc<Mutex<Vec<(PathBuf, Baseline)>>>,
}
impl GitService for StatusModeGit {
    fn status(&self) -> BTreeMap<PathBuf, Status> {
        self.status.clone()
    }
    fn changed_set(&self, _: Baseline) -> BTreeMap<PathBuf, Status> {
        // Deliberately empty / different from status: status mode must not use this set.
        BTreeMap::new()
    }
    fn diff(&self, rel: &Path, baseline: Baseline, _full: bool) -> String {
        self.file_diffs
            .lock()
            .unwrap()
            .push((rel.to_path_buf(), baseline));
        format!("FILEDIFF:{}", rel.display())
    }
    fn diff_directory(&self, rel_dir: &Path, baseline: Baseline) -> String {
        self.dir_diffs
            .lock()
            .unwrap()
            .push((rel_dir.to_path_buf(), baseline));
        format!("DIRDIFF:{}", rel_dir.display())
    }
}

/// Content provider that surfaces the raw_diff string so tests can assert which git path ran.
struct EchoDiffContent;
impl ContentProvider for EchoDiffContent {
    fn render(&self, path: &Path, mode: ViewMode, raw_diff: Option<&str>) -> RenderResult {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        RenderResult {
            content: Text::raw(format!(
                "mode={mode:?};file={name};diff={}",
                raw_diff.unwrap_or("-")
            )),
            notices: Vec::new(),
            source: None,
        }
    }
}

/// Flatten a content `Text` to a plain string for assertions.
fn flatten(text: &Text) -> String {
    text.lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn an_applied_render_exposes_one_complete_active_preview_document() {
    struct CompleteContent;
    impl ContentProvider for CompleteContent {
        fn render(&self, path: &Path, mode: ViewMode, _raw_diff: Option<&str>) -> RenderResult {
            let body = format!(
                "rendered:{}:{mode:?}",
                path.file_name().unwrap().to_string_lossy()
            );
            RenderResult {
                content: Text::raw(body.clone()),
                notices: vec!["bounded fallback notice".into()],
                source: Some(vec![body]),
            }
        }
    }

    let dir = TempDir::new();
    let path = dir.path().join("a.rs");
    std::fs::write(&path, "fn main() {}\n").unwrap();
    let components = Components {
        providers: Box::new(|_resolved| RootProviders {
            git: Arc::new(NoGit),
            content: Box::new(CompleteContent),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        components,
    );
    await_contains(&mut ctrl, "rendered:a.rs:SyntaxContent");

    let document = ctrl
        .active_document()
        .expect("a settled file render is one complete preview document");
    assert_eq!(flatten(document.content()), "rendered:a.rs:SyntaxContent");
    assert_eq!(document.notices(), ["bounded fallback notice"]);
    assert_eq!(
        document.source(),
        Some(["rendered:a.rs:SyntaxContent".to_string()].as_slice())
    );
    assert_eq!(document.presentation().view_mode(), ViewMode::SyntaxContent);
    assert!(!document.presentation().wrap());
    assert!(!document.presentation().pad_left());
    assert_eq!(document.origin().root(), dir.path());
    assert_eq!(document.origin().branch(), &BranchState::Detached);
    assert_eq!(document.origin().absolute_path(), path);
    assert_eq!(document.origin().root_relative_path(), Path::new("a.rs"));
}

#[test]
fn pinning_while_the_new_selection_is_rendering_rejects_without_capturing_it() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.rs"), "1\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "2\n").unwrap();
    let components = Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::new(NoGit),
            content: Box::new(SlowContent {
                delay: Duration::from_millis(80),
            }),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        components,
    );
    await_contains(&mut ctrl, "rendered:a.rs");
    ctrl.pin_active_preview();
    let original = ctrl
        .view_state()
        .pinned
        .expect("settled initial selection was pinned")
        .origin
        .expect("pin retains initial identity");

    ctrl.handle(Intent::NavDown);
    assert!(
        ctrl.view_state().active.rendering,
        "b.rs render is in flight"
    );
    assert!(ctrl.pin_active_preview().redraw);
    assert_eq!(
        ctrl.action_notice(),
        Some("Cannot pin while preview is rendering")
    );
    assert_eq!(
        ctrl.view_state()
            .pinned
            .expect("rejection keeps existing pin")
            .origin,
        Some(original)
    );
}

#[test]
fn a_select_intent_does_not_block_on_a_slow_render_and_content_arrives_later() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.rs"), "1\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "2\n").unwrap();

    let delay = Duration::from_millis(150);
    let components = Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::new(NoGit),
            content: Box::new(SlowContent { delay }), // `delay` is Copy → fresh each call
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        components,
    );

    // A select intent must return far faster than the render takes — it only dispatches.
    let start = Instant::now();
    let fx = ctrl.handle(Intent::NavDown);
    let handle_took = start.elapsed();
    assert!(
        fx.redraw,
        "the select still asks for a redraw (stale content shown meanwhile)"
    );
    // Non-blocking proof: had handle() waited for the render it would take at least `delay`
    // (the worker's sleep). The dispatch is an in-process channel send (sub-millisecond), so
    // a comfortable margin below `delay` is a robust, non-flaky bound.
    assert!(
        handle_took < delay,
        "handle() must not block on the slow render (took {handle_took:?}, render is {delay:?})"
    );
    // The fresh content has not arrived yet — proof the render is off-thread (AC-23).
    assert!(
        !flatten(ctrl.content()).contains("b.rs"),
        "selected file's content must not be ready synchronously"
    );

    // Drain results until the latest selection's content arrives as a later effect.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut redrew = false;
    loop {
        if let Some(p) = ctrl.poll() {
            redrew |= p.redraw;
        }
        if flatten(ctrl.content()).contains("b.rs") {
            break;
        }
        assert!(Instant::now() < deadline, "rendered content never arrived");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(redrew, "the arriving content signalled a redraw via poll()");
    assert_eq!(
        flatten(ctrl.content()),
        "rendered:b.rs",
        "the selected file rendered"
    );
}

#[test]
fn full_diff_mode_asks_git_for_whole_file_context() {
    // PR2 (AC-23 path): cycling a changed file to FullDiff dispatches a render whose worker
    // reads the diff with full_context=true — so the whole file (not just hunks) is diffed.
    let dir = TempDir::new();
    std::fs::write(dir.path().join("c.rs"), "fn main() {}\n").unwrap();
    let mut changed = BTreeMap::new();
    changed.insert(PathBuf::from("c.rs"), Status::Modified);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let git: Arc<dyn GitService> = Arc::new(RecordingGit {
        changed,
        diff_full_calls: calls.clone(),
    });
    let components = Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::clone(&git),
            content: Box::new(SlowContent {
                delay: Duration::from_millis(0),
            }),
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

    // The changed file defaults to the compact Diff; one cycle advances to FullDiff, which
    // dispatches a render whose worker requests a full-context diff.
    ctrl.handle(Intent::CycleView);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if calls.lock().unwrap().iter().any(|&full| full) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the worker never requested a full-context diff"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        calls.lock().unwrap().contains(&true),
        "FullDiff mode must ask git for whole-file context (full_context=true)"
    );
}

#[test]
fn a_superseded_render_does_not_overwrite_a_newer_selection() {
    // Rapid navigation: an earlier file's slow render must not clobber the content of the
    // file the user has since moved to (stale results are dropped by sequence).
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.rs"), "1\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "2\n").unwrap();
    std::fs::write(dir.path().join("c.rs"), "3\n").unwrap();

    let components = Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::new(NoGit),
            content: Box::new(SlowContent {
                delay: Duration::from_millis(80),
            }),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        components,
    );

    // Fire several selections back-to-back; only the last (c.rs) should win.
    ctrl.handle(Intent::NavDown); // b.rs
    ctrl.handle(Intent::NavDown); // c.rs

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if flatten(ctrl.content()) == "rendered:c.rs" {
            break;
        }
        assert!(Instant::now() < deadline, "final selection never rendered");
        std::thread::sleep(Duration::from_millis(5));
    }
    // No sleep, and none needed: renders run on ONE worker thread (`Controller::spawn_worker`) that
    // takes jobs in order and collapses a backlog, so c.rs's result having landed means every
    // earlier job already completed or was collapsed away. Nothing can arrive afterwards.
    ctrl.poll();
    assert_eq!(
        flatten(ctrl.content()),
        "rendered:c.rs",
        "a superseded render must not overwrite the newer selection"
    );
    let document = ctrl
        .active_document()
        .expect("the latest settled file remains the active document");
    assert_eq!(
        document.origin().root_relative_path(),
        Path::new("c.rs"),
        "a stale result cannot replace the active document's captured identity"
    );
}

#[test]
fn a_panicking_renderer_is_contained_and_the_worker_survives() {
    // AC-23 resilience: a renderer panic must not kill the worker (rendering would stop
    // forever) nor crash the app. (The deliberate panic prints to stderr; that is expected.)
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.rs"), "1\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "2\n").unwrap();
    let components = Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::new(NoGit),
            content: Box::new(PanicOnContent { panic_file: "b.rs" }), // `&'static str` is Copy
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        components,
    );

    // Select b.rs → its render() panics; the worker must catch it and surface a placeholder.
    ctrl.handle(Intent::NavDown); // b.rs
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if flatten(ctrl.content()).contains("[content unavailable: renderer error]") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the contained-panic placeholder never arrived (the worker likely died)"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // Now select a.rs → a NORMAL render. Its DISTINCT content can only arrive if the worker
    // survived the earlier panic — a dead worker would leave the placeholder showing forever.
    // This (not the placeholder, which was already on screen) is what proves survival.
    ctrl.handle(Intent::NavUp); // a.rs renders normally
    let deadline2 = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if flatten(ctrl.content()) == "rendered:a.rs" {
            break;
        }
        assert!(
            Instant::now() < deadline2,
            "the worker did not survive the panic (the post-panic render never arrived)"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// while an off-thread render for a newly-selected file is in flight, the content pane
/// must show a loading placeholder (NOT the previous file's body), and the content title must NOT
/// jump to the new file before its body arrives — title and body switch together when the render
/// result lands. A superseded render result (user moved on) must not overwrite the pane.
#[test]
fn a_slow_render_shows_a_loading_placeholder_and_switches_title_with_body() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.rs"), "1\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "2\n").unwrap();
    std::fs::write(dir.path().join("c.rs"), "3\n").unwrap();

    let delay = Duration::from_millis(120);
    let components = Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::new(NoGit),
            content: Box::new(SlowContent { delay }),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        components,
    );

    // Land the initial render for a.rs so a real (non-placeholder) title + body are on screen,
    // giving the loading-state assertion below a meaningful "previous file" to compare against.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if flatten(ctrl.content()) == "rendered:a.rs" {
            break;
        }
        assert!(Instant::now() < deadline, "initial render never landed");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Precondition: a.rs is the displayed file — its name is the content title.
    assert_eq!(
        ctrl.view_state().active.title.as_deref(),
        Some("a.rs"),
        "precondition: a.rs content landed, title is a.rs"
    );

    // Select b.rs — dispatch_render fires. While the render is in flight:
    //   - the body must be the loading placeholder (NOT a.rs's "rendered:a.rs"), and
    //   - the title must still be a.rs (NOT b.rs) — title + body switch together on landing.
    let start = Instant::now();
    let fx = ctrl.handle(Intent::NavDown);
    let handle_took = start.elapsed();
    assert!(
        fx.redraw,
        "the select asks for a redraw (loading state needs a repaint)"
    );
    assert!(
        handle_took < delay,
        "handle() must not block on the slow render (took {handle_took:?}, render is {delay:?})"
    );
    // (a) The body is the loading placeholder — the previous file's content is gone.
    assert_eq!(
        flatten(ctrl.content()),
        LOADING_PLACEHOLDER,
        "while a render is in flight the pane shows the loading placeholder, not the previous \
         file's body"
    );
    // (b) The title has NOT jumped to b.rs ahead of its body — it still names the displayed
    //     content's file (a.rs).
    assert_eq!(
        ctrl.view_state().active.title.as_deref(),
        Some("a.rs"),
        "the content title does not update ahead of the body — it stays on the displayed file \
         (a.rs) until b.rs's render lands"
    );

    // Drain poll until b.rs's render lands. The body and the title switch together.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(p) = ctrl.poll() {
            assert!(p.redraw, "the landing render signals a redraw");
        }
        if flatten(ctrl.content()) == "rendered:b.rs" {
            break;
        }
        assert!(Instant::now() < deadline, "b.rs render never landed");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        flatten(ctrl.content()),
        "rendered:b.rs",
        "the selected file's rendered content arrived"
    );
    assert_eq!(
        ctrl.view_state().active.title.as_deref(),
        Some("b.rs"),
        "the title switched to b.rs together with its body"
    );
}

/// the content-pane left gap (`content_pad_left`) keys off the DISPLAYED content, not the tree
/// cursor — the same lockstep the title obeys. Selecting a markdown file while a code file is shown
/// must NOT flip the gap on before the markdown body lands, or the gap would jump ahead of the body
/// during an async render (the exact bug the applied-display-keyed design avoids).
#[test]
fn the_left_gap_follows_the_displayed_file_not_the_selection_during_a_slow_render() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.rs"), "fn main() {}\n").unwrap(); // code → no gap
    std::fs::write(dir.path().join("b.md"), "# hi\n").unwrap(); // markdown → gap

    let delay = Duration::from_millis(120);
    let components = Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::new(NoGit),
            content: Box::new(SlowContent { delay }),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        components,
    );

    // Land a.rs (code): no gap.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if flatten(ctrl.content()) == "rendered:a.rs" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "initial a.rs render never landed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !ctrl.view_state().active.pad_left,
        "precondition: the displayed code file has no gap"
    );

    // Select b.md (markdown). Its render is in flight: the gap must STAY OFF (it follows the still-
    // displayed a.rs), exactly as the title stays on a.rs — never flipping to b.md's mode early.
    ctrl.handle(Intent::NavDown);
    assert_eq!(
        flatten(ctrl.content()),
        LOADING_PLACEHOLDER,
        "precondition: b.md's render is in flight"
    );
    assert!(
        !ctrl.view_state().active.pad_left,
        "the gap does not flip on ahead of the body — it tracks the displayed a.rs, not selected b.md"
    );

    // b.md's body lands: now the gap turns on, in lockstep with the body/title.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if flatten(ctrl.content()) == "rendered:b.md" {
            break;
        }
        assert!(Instant::now() < deadline, "b.md render never landed");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        ctrl.view_state().active.pad_left,
        "once the markdown body lands, the gap is on"
    );
}

/// a superseded render result (the user navigated on before it landed) must not
/// overwrite the loading placeholder nor the current pane — it's dropped by the seq guard in
/// `poll`. Two back-to-back selects leave only the LATEST file's render eligible to land.
#[test]
fn a_superseded_render_does_not_overwrite_the_loading_placeholder_nor_the_pane() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.rs"), "1\n").unwrap();
    std::fs::write(dir.path().join("b.rs"), "2\n").unwrap();
    std::fs::write(dir.path().join("c.rs"), "3\n").unwrap();

    let components = Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::new(NoGit),
            content: Box::new(SlowContent {
                delay: Duration::from_millis(80),
            }),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        components,
    );

    // Land the initial render for a.rs first (real content on screen).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if flatten(ctrl.content()) == "rendered:a.rs" {
            break;
        }
        assert!(Instant::now() < deadline, "initial render never landed");
        std::thread::sleep(Duration::from_millis(5));
    }

    // Rapid back-to-back navigation: a.rs → b.rs → c.rs. Each dispatch bumps `latest_seq`, so
    // b.rs's render is superseded the moment c.rs is selected — its result must be dropped by
    // `poll` (never applied), leaving only c.rs eligible to land.
    ctrl.handle(Intent::NavDown); // b.rs (loading placeholder showing; b.rs render in flight)
    assert_eq!(
        flatten(ctrl.content()),
        LOADING_PLACEHOLDER,
        "after selecting b.rs the pane shows the loading placeholder"
    );
    ctrl.handle(Intent::NavDown); // c.rs (supersedes b.rs; loading placeholder still showing)
    assert_eq!(
        flatten(ctrl.content()),
        LOADING_PLACEHOLDER,
        "after selecting c.rs the pane still shows the loading placeholder (b.rs's render was \
         superseded, not applied)"
    );

    // Only c.rs's render may land. Give any stale (b.rs) result a chance to wrongly land, then
    // re-check that c.rs is the displayed content.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if flatten(ctrl.content()) == "rendered:c.rs" {
            break;
        }
        assert!(Instant::now() < deadline, "c.rs render never landed");
        std::thread::sleep(Duration::from_millis(5));
    }
    // No sleep: the single ordered worker means c.rs landing implies b.rs's job already completed
    // or was collapsed, so no stale result can arrive after this point.
    //
    // Scope, so this is not over-trusted: it does NOT prove `poll`'s `seq == latest_seq` guard.
    // Removing that guard does not fail it, because the polling loop above drains b.rs's earlier
    // result while waiting for c.rs. The guard is proved separately, by forcing the ordering with a
    // gated renderer, in `a_result_superseded_before_it_lands_is_dropped_by_poll`. This stays an
    // end-to-end sanity check of the happy path.
    ctrl.poll();
    assert_eq!(
        flatten(ctrl.content()),
        "rendered:c.rs",
        "a superseded render (b.rs) must not overwrite the newer selection (c.rs)"
    );
}

// ---- content-pane resize → markdown reflow (the table fix) --------------------------------

/// A content provider that records the wrap `width` handed to every `render_at_width` call and
/// returns `lines` short lines, the first of which encodes that width (`w=<width>:<name>`). It lets
/// a test observe (a) that a content-pane resize threads the new pane width into the render, and
/// (b) that a reflow preserves view state — the body has enough lines to scroll and carries a
/// stable `lineN` token to search for.
struct WidthProbe {
    widths: Arc<Mutex<Vec<Option<u16>>>>,
    lines: usize,
}
impl WidthProbe {
    fn body(&self, width: Option<u16>, name: &str) -> RenderResult {
        let mut s = format!("w={width:?}:{name}");
        for i in 1..self.lines {
            s.push_str(&format!("\nline{i}"));
        }
        RenderResult {
            content: Text::raw(s),
            notices: Vec::new(),
            source: None,
        }
    }
}
impl ContentProvider for WidthProbe {
    fn render(&self, path: &Path, mode: ViewMode, raw_diff: Option<&str>) -> RenderResult {
        self.render_at_width(path, mode, raw_diff, None, None, DiffRenderMode::default())
    }
    fn render_at_width(
        &self,
        path: &Path,
        _mode: ViewMode,
        _raw_diff: Option<&str>,
        width: Option<u16>,
        _pane_width: Option<u16>,
        _diff_render_mode: DiffRenderMode,
    ) -> RenderResult {
        self.widths.lock().unwrap().push(width);
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        self.body(width, &name)
    }
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// Spin `poll()` until the content pane contains `marker` (or the deadline trips).
fn await_contains(ctrl: &mut Controller, marker: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if flatten(ctrl.content()).contains(marker) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "content never contained {marker:?}; was {:?}",
            flatten(ctrl.content())
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn width_probe_components(widths: Arc<Mutex<Vec<Option<u16>>>>, lines: usize) -> Components {
    Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::new(NoGit),
            content: Box::new(WidthProbe {
                widths: Arc::clone(&widths),
                lines,
            }),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    }
}

/// The core of the table fix: a content-pane *width* change re-renders rendered markdown at the new
/// pane width (so glow lays out tables to fit), while a *height*-only change does not (glow's layout
/// does not depend on height — re-rendering would be wasted work and would flash the pane).
#[test]
fn a_width_change_reflows_markdown_at_the_new_width_but_a_height_change_does_not() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("doc.md"), "# hi\n").unwrap();
    let widths = Arc::new(Mutex::new(Vec::new()));
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        width_probe_components(Arc::clone(&widths), 5),
    );

    // The initial render happens before any draw measured the pane → width unknown (None).
    await_contains(&mut ctrl, "w=None:doc.md");

    // A width change reflows markdown at the new pane width.
    ctrl.set_content_viewport(50, 10);
    await_contains(&mut ctrl, "w=Some(50):doc.md");
    assert!(
        widths.lock().unwrap().contains(&Some(50)),
        "a resize must thread the new pane width into the markdown render: {:?}",
        widths.lock().unwrap()
    );

    // A height-only change (same width) must NOT reflow — no further render is dispatched.
    // `render_seq` is bumped synchronously inside dispatch, BEFORE the worker spawns, so an
    // unchanged seq proves the absence outright; the delegate count is corroboration, not the
    // oracle (it lags the dispatch by a thread hop, so on its own it would pass vacuously).
    let before = widths.lock().unwrap().len();
    let seq_before = ctrl.render_seq();
    ctrl.set_content_viewport(50, 14);
    assert_eq!(
        ctrl.render_seq(),
        seq_before,
        "a height-only change must not dispatch a re-render"
    );
    ctrl.poll();
    assert_eq!(
        widths.lock().unwrap().len(),
        before,
        "a height-only change must not re-render markdown"
    );
}

/// Draws real frames and settles each selection, for tests about what a frame's own measurements
/// cause. A file's length comes from its name: `long*` is several screens, `medium*` one and a half,
/// `short*` a few lines, and `edge*` fits only in the columns a scrollbar would take. `side*` is
/// several screens too, but fewer in more columns, as a side-by-side diff is.
struct FrameLoop {
    ctrl: Controller,
    /// The width of every delegate run, a job's second one included.
    runs: Arc<Mutex<Vec<Option<u16>>>>,
    /// The width of a markdown file or a diff with the whole pane to itself, as last drawn.
    all_columns: Arc<AtomicU16>,
    /// Git answers once this is free.
    git_held: Arc<Mutex<()>>,
    terminal: ratatui::Terminal<ratatui::backend::TestBackend>,
    _dir: TempDir,
}

const FRAME_ROWS: u16 = 20;
/// Rows inside the content pane's border.
const PANE_ROWS: usize = FRAME_ROWS as usize - 2;

struct LengthByName {
    runs: Arc<Mutex<Vec<Option<u16>>>>,
    all_columns: Arc<AtomicU16>,
}
impl LengthByName {
    /// The rows of the file called `name`, in the columns a scrollbar leaves or in all of them.
    fn rows(name: &str, all_columns: bool) -> usize {
        match name.get(..4) {
            Some("long") => 4 * PANE_ROWS,
            Some("medi") => PANE_ROWS + PANE_ROWS / 2,
            Some("edge") if all_columns => PANE_ROWS,
            Some("edge") => PANE_ROWS + 2,
            // Some text takes fewer rows in fewer columns: too long in all of them, not in fewer.
            Some("quot") if all_columns => PANE_ROWS + 2,
            Some("quot") => PANE_ROWS,
            Some("deep") if all_columns => PANE_ROWS + 12,
            Some("deep") => PANE_ROWS + 10,
            Some("cut1") => PANE_ROWS + 2,
            Some("cut4") if all_columns => PANE_ROWS,
            Some("cut4") => PANE_ROWS - 1,
            Some("over") => PANE_ROWS / 2 + 1,
            Some("fail" | "flop") => PANE_ROWS,
            Some("side") if all_columns => 3 * PANE_ROWS,
            Some("side") => 4 * PANE_ROWS,
            _ => 3,
        }
    }
}
impl ContentProvider for LengthByName {
    fn render(&self, _: &Path, _: ViewMode, _: Option<&str>) -> RenderResult {
        unreachable!("the worker renders at a width")
    }
    fn render_at_width(
        &self,
        path: &Path,
        _: ViewMode,
        _: Option<&str>,
        _: Option<u16>,
        width: Option<u16>,
        _: DiffRenderMode,
    ) -> RenderResult {
        self.runs.lock().unwrap().push(width);
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let all_columns = self.all_columns.load(Ordering::SeqCst);
        let rows = Self::rows(&name, width.is_none_or(|width| width >= all_columns));
        let mut lines = vec![format!("w={width:?}:{name}")];
        let columns = usize::from(all_columns);
        match name.get(..4) {
            // Two rows each in any of them.
            Some("thou") => lines.extend((1..1_050).map(|_| "x".repeat(100))),
            Some("over") => {
                lines.extend((1..rows).map(|_| "x".repeat((2 * columns).saturating_sub(5))))
            }
            Some("wide") => lines.push("x".repeat(200)),
            Some("fill") => lines.extend((1..12).map(|_| "x".repeat(width.unwrap_or(0).into()))),
            Some("wrap") => lines.extend((1..10).map(|_| "x".repeat(60))),
            // Fills its rows, which are too many until the pane is zoomed. Then they just fit, or
            // with room to spare.
            Some(kind @ ("fold" | "room")) => {
                let given = width.unwrap();
                let rows = match given {
                    ..80 => 40,
                    _ if kind == "room" => PANE_ROWS - 2,
                    _ if given < all_columns => PANE_ROWS + 1,
                    _ => PANE_ROWS,
                };
                let columns = usize::from(given);
                lines.extend((1..rows).map(|_| "x".repeat(columns)));
            }
            _ => lines.extend((1..rows).map(|i| format!("line{i}"))),
        }
        // One that is cut short has a notice at both widths, one that fails only at the full one.
        let fails = name.starts_with("fail") || name.starts_with("flop");
        let failed = fails && width.is_none_or(|width| width >= all_columns);
        let noticed = failed || name.starts_with("cut");
        RenderResult {
            content: Text::raw(lines.join("\n")),
            notices: noticed.then(|| "a notice".into()).into_iter().collect(),
            source: Some(lines),
        }
    }
}

/// Reports every file under a folder as changed, so `d` shows them and their folders. Says so only
/// while nobody else holds the lock.
struct AllChanged(Vec<PathBuf>, Arc<Mutex<()>>);
impl GitService for AllChanged {
    fn status(&self) -> BTreeMap<PathBuf, Status> {
        let _held = self.1.lock().unwrap();
        self.0
            .iter()
            .map(|file| (file.clone(), Status::Modified))
            .collect()
    }
    fn changed_set(&self, _: Baseline) -> BTreeMap<PathBuf, Status> {
        self.status()
    }
    fn diff(&self, path: &Path, _: Baseline, _: bool) -> String {
        assert!(
            self.0.iter().any(|file| file == path),
            "a folder is no file"
        );
        "diff".into()
    }
    fn diff_directory(&self, _: &Path, _: Baseline) -> String {
        "diff".into()
    }
}

impl FrameLoop {
    /// Launched on clean files, outside a repository.
    fn new(files: &[&str], columns: u16) -> Self {
        Self::launch(files, columns, false)
    }

    fn launch(files: &[&str], columns: u16, changed: bool) -> Self {
        let mut frames = Self::before_the_first_frame(files, columns, changed);
        frames.settle();
        frames
    }

    fn before_the_first_frame(files: &[&str], columns: u16, changed: bool) -> Self {
        let dir = TempDir::new();
        for file in files {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            // As many bytes as its rows would fill halfway: the worker goes by size at first.
            let name = path.file_name().unwrap().to_str().unwrap();
            let bytes = match name.get(..4) {
                Some("cut1" | "flop") => 5,
                Some("cut2") => 5000,
                _ => LengthByName::rows(name, false) * usize::from(columns) / 2,
            };
            std::fs::write(&path, "x".repeat(bytes)).unwrap();
        }
        let git_held = Arc::<Mutex<()>>::default();
        let git: Arc<dyn GitService> = if changed {
            let files = files.iter().map(PathBuf::from).collect();
            Arc::new(AllChanged(files, Arc::clone(&git_held)))
        } else {
            Arc::new(NoGit)
        };
        let runs = Arc::new(Mutex::new(Vec::new()));
        let all_columns = Arc::new(AtomicU16::new(0));
        let probe = (Arc::clone(&runs), Arc::clone(&all_columns));
        let components = Components {
            providers: Box::new(move |_resolved| RootProviders {
                git: Arc::clone(&git),
                content: Box::new(LengthByName {
                    runs: Arc::clone(&probe.0),
                    all_columns: Arc::clone(&probe.1),
                }),
            }),
            editor: Box::new(NoEditor),
            clipboard: Box::new(common::RecordingClipboard::default()),
            renderers: None,
        };
        let mut ctrl = Controller::new(
            common::resolved(dir.path().to_path_buf(), changed),
            Baseline::Head,
            components,
        );
        if changed {
            ctrl.handle(Intent::ToggleStatusMode);
        }
        Self {
            ctrl,
            runs,
            all_columns,
            git_held,
            terminal: Self::terminal(columns),
            _dir: dir,
        }
    }

    fn terminal(columns: u16) -> ratatui::Terminal<ratatui::backend::TestBackend> {
        Self::terminal_of(columns, FRAME_ROWS)
    }

    fn terminal_of(columns: u16, rows: u16) -> ratatui::Terminal<ratatui::backend::TestBackend> {
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(columns, rows)).unwrap()
    }

    /// Draw one frame and feed its measurements back, as the run loop does. Returns whether it asks
    /// for another one.
    fn frame(&mut self) -> bool {
        let view = self.ctrl.view_state();
        let (ctrl, terminal) = (&mut self.ctrl, &mut self.terminal);
        let all_columns = &self.all_columns;
        let mut again = false;
        terminal
            .draw(|frame| {
                let viewports = herdr_file_viewer::presenter::draw(frame, &view);
                let geometry = herdr_file_viewer::presenter::geometry(frame.area(), &view);
                if let Some(title) = geometry.content_title_rect {
                    all_columns.store(title.width - 1, Ordering::SeqCst); // the left gap
                }
                again = ctrl.set_drawn_frame(viewports, geometry);
            })
            .unwrap();
        again
    }

    /// Draw and poll as the run loop does until a frame causes no more work.
    fn settle(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let again = self.frame();
            assert!(Instant::now() < deadline, "the pane never settles");
            if !again && !self.ctrl.awaiting_worker() {
                return;
            }
            self.land();
        }
    }

    /// Take the render on its way without drawing it.
    fn land(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.ctrl.awaiting_worker() {
            self.ctrl.poll();
            assert!(Instant::now() < deadline, "nothing lands");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The renders dispatched and the delegate runs made until the pane settles after `act`.
    fn cost(&mut self, act: impl FnOnce(&mut Self)) -> (u64, usize) {
        let before = (self.ctrl.render_seq(), self.runs.lock().unwrap().len());
        act(self);
        self.settle();
        (
            self.ctrl.render_seq() - before.0,
            self.runs.lock().unwrap().len() - before.1,
        )
    }

    /// Select the row called `name` directly, without passing any other.
    fn select(&mut self, name: &str) -> (u64, usize) {
        let nodes = self.ctrl.tree().visible_nodes();
        let to = nodes.iter().position(|n| n.path.ends_with(name)).unwrap();
        let cost = self.cost(|frames| {
            let step = if frames.ctrl.tree().cursor() < to {
                Intent::NavDown
            } else {
                Intent::NavUp
            };
            assert_eq!(frames.ctrl.tree().cursor().abs_diff(to), 1, "one step away");
            frames.ctrl.handle(step);
        });
        self.assert_laid_out_as_drawn(name); // whatever it cost
        cost
    }

    fn assert_laid_out_as_drawn(&self, name: &str) {
        let drawn = self.width();
        assert_eq!(
            self.ctrl.content().lines[0].to_string(),
            format!("w=Some({drawn}):{name}")
        );
    }

    fn width(&self) -> u16 {
        self.ctrl.active_interaction().viewport_width
    }

    fn has_scrollbar(&self) -> bool {
        let buffer = self.terminal.backend().buffer();
        buffer.content().iter().any(|cell| cell.symbol() == "▐")
    }
}

/// `Rendering…` is one line, so between two long files the scrollbar goes and comes back. That is
/// not a resize: each file is rendered once, at the width it is shown at.
#[test]
fn a_scrollbar_that_comes_and_goes_does_not_render_a_file_again() {
    let mut frames = FrameLoop::new(&["long1.md", "long2.md", "long3.md"], 100);
    let beside_bar = frames.width();
    for name in ["long2.md", "long3.md", "long2.md", "long1.md"] {
        assert_eq!(frames.select(name), (1, 1), "{name}");
        assert_eq!(frames.width(), beside_bar);
    }

    // Two steps in quick succession, with the placeholder already on screen for the second.
    let (renders, _) = frames.cost(|frames| {
        frames.ctrl.handle(Intent::NavDown);
        frames.frame();
        frames.ctrl.handle(Intent::NavUp);
    });
    assert_eq!(renders, 2, "one per selection");
    assert_eq!(frames.width(), beside_bar);
}

/// Every file gets the width it would get on its own, whatever was open before it: the scrollbar's
/// columns too when it fits without one. It appears once, already at that width.
#[test]
fn a_file_is_shown_once_at_the_width_that_suits_it() {
    let files = ["edge.md", "long.md", "medium.md", "short.md"];
    let mut frames = FrameLoop::new(&files, 100);
    let full = frames.width();
    // A file well over two screens, or well under one, takes a single run even after the other kind:
    // laying a long file out twice would double the wait for it.
    assert_eq!(frames.select("long.md"), (1, 1));
    let beside_bar = frames.width();
    assert_eq!(full - beside_bar, 2, "the scrollbar and its gap");

    assert_eq!(frames.select("edge.md"), (1, 2), "tried in both");
    assert_eq!(frames.width(), full, "it fits without a scrollbar");
    assert_eq!(frames.select("long.md"), (1, 1));
    assert_eq!(frames.width(), beside_bar);
    assert_eq!(frames.select("medium.md"), (1, 2), "tried in both");
    assert_eq!(frames.width(), beside_bar);
    assert_eq!(frames.select("short.md"), (1, 1));
    assert_eq!(frames.width(), full);
}

/// Nested quotes can take fewer rows in fewer columns. Such a file is too long for the whole width,
/// and beside the scrollbar it fits and needs none. It must settle, not be laid out for one width
/// after the other for as long as it is on screen.
#[test]
fn a_file_that_fits_neither_width_settles_on_the_narrower() {
    let mut frames = FrameLoop::new(&["edge.md", "quote.md"], 100);
    let full = frames.width();
    let cost = frames.cost(|frames| {
        frames.ctrl.handle(Intent::NavDown);
    });
    assert_eq!(cost, (1, 2), "tried in both");
    let shown = frames.ctrl.content().lines[0].to_string();
    assert_eq!(shown, format!("w=Some({}):quote.md", full - 2));
    assert_eq!(frames.width(), full, "with no scrollbar to make room for");
}

/// A line limit makes a file's size a poor guess of its length: many short lines can still be cut
/// short of a screen's end or past it.
#[test]
fn a_file_cut_short_is_laid_out_at_the_width_it_is_drawn_at() {
    let mut frames = FrameLoop::new(&["a.md", "cut1.md", "cut2.md"], 100);
    let full = frames.width();
    frames.select("cut1.md"); // small, and too long for the pane
    assert_eq!(full - frames.width(), 2);
    frames.select("cut2.md"); // large, and it fits
    assert_eq!(full, frames.width());
}

/// The first frame after a resize still has the rows counted at the old width. That says nothing
/// about whether the file fits in the new one.
#[test]
fn a_file_that_fits_the_zoomed_pane_gets_all_of_its_columns() {
    let mut frames = FrameLoop::new(&["a.md", "fold.md"], 100);
    let full = frames.width();
    frames.select("fold.md");
    assert_eq!(full - frames.width(), 2, "long beside the tree");
    let (renders, _) = frames.cost(|frames| {
        frames.ctrl.handle(Intent::ToggleZoom);
    });
    assert_eq!(renders, 1, "both widths were tried before it was shown");
    frames.assert_laid_out_as_drawn("fold.md");
    assert_eq!(frames.width(), 97);
}

/// The layout for fewer columns stays only as long as the file is too long for all of them.
#[test]
fn a_file_on_the_narrower_width_gets_all_columns_once_it_fits_them() {
    // Beside a scrollbar `edge.md` still needs it, and `quote.md` does not. Both files fit all columns
    // in a pane of so many rows.
    for (name, enough) in [("edge.md", PANE_ROWS), ("quote.md", PANE_ROWS + 2)] {
        let borders = 2;
        let terminal = |rows: usize| FrameLoop::terminal_of(100, rows as u16 + borders);
        // From a code file, whose view is one column wider: the rows are counted at the right width.
        let mut frames = FrameLoop::new(&["a.rs", name], 100);
        frames.terminal = terminal(enough - 1);
        frames.settle();
        let cost = frames.cost(|frames| {
            frames.ctrl.handle(Intent::NavDown);
        });
        assert_eq!(cost, (1, 2), "{name}: tried in both");
        let laid_out = |frames: &FrameLoop| frames.ctrl.content().lines[0].to_string();
        let narrow = laid_out(&frames);

        // A frame that changes nothing about the pane renders nothing.
        assert_eq!(frames.cost(|_| ()), (0, 0));

        frames.terminal = terminal(enough);
        frames.settle();
        frames.assert_laid_out_as_drawn(name);
        assert_ne!(laid_out(&frames), narrow, "{name}");
    }

    // A notice takes a row of the pane, once.
    let mut frames = FrameLoop::new(&["a.md", "cut4.md"], 100);
    frames.cost(|frames| {
        frames.ctrl.handle(Intent::NavDown);
    });
    frames.terminal = FrameLoop::terminal_of(100, FRAME_ROWS + 1);
    frames.settle();
    frames.assert_laid_out_as_drawn("cut4.md");
    assert!(!frames.has_scrollbar());

    // One that is too long at any width is not tried again for each row the pane gains.
    let mut frames = FrameLoop::new(&["long.md"], 100);
    let taller = |frames: &mut FrameLoop| frames.terminal = FrameLoop::terminal_of(100, 30);
    assert_eq!(frames.cost(taller), (0, 0));
}

/// A pane that gains rows renders nothing until the file may fit without its scrollbar, and shows
/// nothing else until it does. A reader at the end of the file stays there.
#[test]
fn a_pane_that_gains_rows_keeps_a_long_file_as_it_is_until_it_fits() {
    // The rows in all of the columns, the rows beside a scrollbar, and the pane heights that render.
    // In fewer columns one file takes the same rows. The other could take up to twice as many, so it
    // is tried at half of them.
    let medium = (27, 27, vec![27]);
    let side = (54, 72, vec![36, 54]);
    for (name, (fits_in, beside_bar, expected)) in [("medium.md", medium), ("side.md", side)] {
        let mut frames = FrameLoop::new(&["a.md", name], 100);
        frames.select(name);
        frames.ctrl.handle(Intent::ToggleFocus);
        for _ in 0..8 {
            frames.ctrl.handle(Intent::PageDown);
        }
        let mut rendered = Vec::new();
        for rows in PANE_ROWS..=fits_in {
            let (renders, _) = frames.cost(|frames| {
                frames.terminal = FrameLoop::terminal_of(100, rows as u16 + 2);
            });
            assert!(renders <= 1, "{name} in {rows} rows");
            rendered.extend((renders == 1).then_some(rows));
            let end = if rows < fits_in { beside_bar - rows } else { 0 };
            assert_eq!(usize::from(frames.ctrl.content_scroll()), end, "{name}");
            frames.assert_laid_out_as_drawn(name);
        }
        assert_eq!(rendered, expected, "{name}");
        assert!(!frames.has_scrollbar());
    }
}

/// The answer to a key press takes a row for a while. A file that needs the row gets a scrollbar until
/// it is free again, and one that has a scrollbar does not lose the reader's place to it.
#[test]
fn a_passing_notice_takes_a_row_only_while_it_shows() {
    let mut frames = FrameLoop::new(&["a.md", "edge.md"], 100);
    frames.select("edge.md");
    let full = frames.width();
    let notice = |frames: &mut FrameLoop| {
        frames.ctrl.handle(Intent::CopyRepoPath);
        assert_eq!(frames.ctrl.notices().len(), 1);
    };
    assert_eq!(frames.cost(notice).0, 1);
    assert_eq!(full - frames.width(), 2);
    frames.assert_laid_out_as_drawn("edge.md");
    // A reload under the notice is laid out for the rows there are.
    std::fs::write(frames._dir.path().join("edge.md"), "changed").unwrap();
    let (renders, _) = frames.cost(|frames| {
        frames.ctrl.handle_focus_gained();
    });
    assert_eq!(renders, 1);
    assert_eq!(full - frames.width(), 2);
    let (renders, _) = frames.cost(|frames| {
        frames.ctrl.handle(Intent::ToggleFocus); // any key clears it
    });
    assert_eq!(renders, 1);
    assert_eq!(frames.width(), full);
    frames.assert_laid_out_as_drawn("edge.md");

    let mut frames = FrameLoop::new(&["a.md", "side.md"], 100);
    frames.select("side.md");
    frames.ctrl.handle(Intent::ToggleFocus);
    for _ in 0..8 {
        frames.ctrl.handle(Intent::PageDown);
    }
    let (all_columns, beside_bar) = (3 * PANE_ROWS, 4 * PANE_ROWS);
    let grow = |frames: &mut FrameLoop, rows: usize| {
        frames.terminal = FrameLoop::terminal_of(100, rows as u16 + 2);
        frames.settle();
    };
    grow(&mut frames, all_columns - 1);
    notice(&mut frames);
    grow(&mut frames, all_columns); // enough, but for the notice
    let end = beside_bar - (all_columns - 1);
    assert_eq!(usize::from(frames.ctrl.content_scroll()), end);
    assert!(frames.has_scrollbar());
}

/// The pane the next file gets is all of it, whatever notices and scrollbars the last one had.
#[test]
fn the_file_before_does_not_change_the_room_for_the_next() {
    for (before, step) in [
        ("cut3.md", Intent::NavDown),
        ("wide.rs", Intent::NavUp),
        ("copied.md", Intent::NavDown),
    ] {
        let mut frames = FrameLoop::new(&[before, "edge.md"], 100);
        if step == Intent::NavUp {
            frames.ctrl.handle(Intent::NavDown); // the first file is `edge.md`
            frames.settle();
        }
        if before == "copied.md" {
            frames.ctrl.handle(Intent::CopyAbsPath); // says so until the next key
            frames.settle();
        }
        let cost = frames.cost(|frames| {
            frames.ctrl.handle(step);
        });
        assert_eq!(
            cost,
            (1, 2),
            "after {before}: once in each width, before it is shown"
        );
        frames.assert_laid_out_as_drawn("edge.md");
    }
}

/// A renderer that fails at one width and works at the other. Its notice takes a row, so what is too
/// long with it may look as if it fits without it, and would be tried again for ever.
#[test]
fn a_file_that_fails_in_all_columns_settles_too() {
    // By its size the first one is long and gets the narrower width first. The other is tried in all of
    // the columns, and a frame has to show that its fallback is too long for them.
    for (name, renders) in [("fail.md", 1), ("flop.md", 2)] {
        let mut frames = FrameLoop::new(&["a.md", name], 100);
        let full = frames.width();
        let cost = frames.cost(|frames| {
            frames.ctrl.handle(Intent::NavDown);
        });
        assert_eq!(cost, (renders, 2), "{name}: once at each width");
        let shown = frames.ctrl.content().lines[0].to_string();
        assert_eq!(shown, format!("w=Some({}):{name}", full - 2));
    }
}

/// What one file was too long for says nothing about the next.
#[test]
fn a_file_that_fits_all_columns_gets_them_after_one_that_did_not() {
    let mut frames = FrameLoop::new(&["a.md", "deep.md", "quote.md"], 100);
    let mut down_at = |rows: u16| {
        frames.terminal = FrameLoop::terminal_of(100, rows);
        frames.settle();
        frames.cost(|frames| {
            frames.ctrl.handle(Intent::NavDown);
        });
    };
    down_at(FRAME_ROWS + 10); // `deep.md` is too long for all columns here
    down_at(FRAME_ROWS); // and `quote.md` here, but not in two rows more
    frames.terminal = FrameLoop::terminal_of(100, FRAME_ROWS + 2);
    frames.settle();
    frames.assert_laid_out_as_drawn("quote.md");
}

/// A file that changed on disk is laid out again at the width it already has. With more columns, and
/// so fewer rows, in between, a reader at the end of it would be moved up.
#[test]
fn a_reload_keeps_the_place_at_the_end_of_a_long_file() {
    let mut frames = FrameLoop::launch(&["a.rs", "side.rs"], 100, true);
    frames.select("side.rs");
    frames.ctrl.handle(Intent::ToggleFocus);
    for _ in 0..8 {
        frames.ctrl.handle(Intent::PageDown);
    }
    frames.settle();
    let end = frames.ctrl.content_scroll();
    assert_eq!(
        usize::from(end),
        3 * PANE_ROWS,
        "four screens, the last one shown"
    );

    std::fs::write(frames._dir.path().join("side.rs"), "changed").unwrap();
    let cost = frames.cost(|frames| {
        frames.ctrl.handle_focus_gained();
    });
    assert_eq!(
        cost,
        (1, 1),
        "the scrollbar on screen says more than the size of the file"
    );
    assert_eq!(frames.ctrl.content_scroll(), end);
    frames.assert_laid_out_as_drawn("side.rs");

    // As when a divider is dragged: the next width comes before the file is laid out for the last.
    let (renders, _) = frames.cost(|frames| {
        for columns in [104, 100] {
            frames.terminal = FrameLoop::terminal(columns);
            frames.frame();
        }
    });
    assert_eq!(renders, 2);
    assert_eq!(frames.ctrl.content_scroll(), end);
}

/// A renderer fills its lines up to the width, so in a narrower pane each takes a second row until the
/// file is laid out again. That must not pass for a longer file.
#[test]
fn a_narrower_pane_does_not_give_a_short_file_a_scrollbar() {
    let mut frames = FrameLoop::new(&["fill.md"], 130);
    assert!(!frames.has_scrollbar());
    let mut flashed = false;
    let (renders, _) = frames.cost(|frames| {
        frames.terminal = FrameLoop::terminal(120);
        while frames.frame() {
            flashed |= frames.has_scrollbar();
        }
        flashed |= frames.has_scrollbar();
    });
    assert!(!flashed);
    assert_eq!(renders, 1);
    frames.assert_laid_out_as_drawn("fill.md");
}

/// Whether a wrapped file has a scrollbar depends on the file and the pane, not on the frame before.
/// Nothing may be pressed for a while, so the frame that shows it wrong has to ask for the next one.
#[test]
fn a_wrapped_file_has_its_scrollbar_whatever_the_pane_was_before() {
    // Each line fits a row in 100 columns, and takes two in 85: ten rows, or nineteen.
    let mut frames = FrameLoop::new(&["wrap.rs"], 100);
    frames.ctrl.handle(Intent::ToggleWrap);
    frames.settle();
    assert!(!frames.has_scrollbar(), "at first");
    // At 30 columns only the tree shows.
    for (columns, scrollbar) in [
        (85, true),
        (100, false),
        (30, false),
        (85, true),
        (30, false),
    ] {
        frames.terminal = FrameLoop::terminal(columns);
        frames.settle();
        assert_eq!(frames.has_scrollbar(), scrollbar, "{columns} columns");
    }
    frames.terminal = FrameLoop::terminal(100);
    frames.settle();
    assert!(!frames.has_scrollbar(), "shown again");

    // A pane with more rows than a long file has lines, which wrap to twice as many.
    let mut frames = FrameLoop::new(&["thou.rs"], 100);
    frames.ctrl.handle(Intent::ToggleWrap);
    frames.terminal = FrameLoop::terminal_of(100, 1_100);
    frames.settle();
    assert!(frames.has_scrollbar());
}

/// A folder's diff appears once at the right width, like a file.
#[test]
fn a_folder_diff_is_rendered_at_the_width_it_is_drawn_at() {
    let files = ["long/long/long/a.rs", "long/long/long/b.rs"];
    let mut frames = FrameLoop::launch(&files, 100, true);
    for step in [Intent::NavUp, Intent::NavUp, Intent::NavUp, Intent::NavDown] {
        let (renders, _) = frames.cost(|frames| {
            frames.ctrl.handle(step);
        });
        assert_eq!(renders, 1, "after {step:?}");
        frames.assert_laid_out_as_drawn("long");
    }
}

/// And it is laid out again when the pane changes under it.
#[test]
fn a_folder_diff_follows_the_pane() {
    let mut frames = FrameLoop::launch(&["over/a.rs"], 100, true);
    frames.cost(|frames| {
        frames.ctrl.handle(Intent::NavUp);
    });
    let full = frames.width();
    frames.assert_laid_out_as_drawn("over");

    // Wrapped, it is too long for the pane and gets a scrollbar.
    frames.ctrl.handle(Intent::ToggleWrap);
    frames.settle();
    assert_eq!(full - frames.width(), 2);
    frames.assert_laid_out_as_drawn("over");

    let wider = |frames: &mut FrameLoop| frames.terminal = FrameLoop::terminal(130);
    assert_eq!(frames.cost(wider).0, 1);
    assert!(frames.width() > full);
    frames.assert_laid_out_as_drawn("over");

    // Its lines fill the wider pane, and would take two rows each in the narrower one.
    let mut frames = FrameLoop::launch(&["fill/a.rs"], 130, true);
    frames.ctrl.handle(Intent::NavUp);
    frames.ctrl.handle(Intent::ToggleWrap);
    frames.settle();
    let narrower = |frames: &mut FrameLoop| frames.terminal = FrameLoop::terminal(100);
    assert_eq!(frames.cost(narrower), (1, 1));
    assert!(!frames.has_scrollbar());
    frames.assert_laid_out_as_drawn("fill");
}

/// A folder's diff on its way is not started over when the pane changes, so it is laid out for the
/// pane there was. The frame that shows it sees that.
#[test]
fn a_folder_diff_lands_in_another_pane_than_it_was_made_for() {
    // Before the pane was drawn at all.
    let mut frames = FrameLoop::before_the_first_frame(&["long/a.rs"], 100, true);
    frames.ctrl.handle(Intent::NavUp);
    frames.land();
    assert_eq!(
        frames.ctrl.content().lines[0].to_string(),
        "w=None:long",
        "the width is not known yet"
    );
    assert_eq!(frames.cost(|_| ()).0, 1);
    frames.assert_laid_out_as_drawn("long");

    // One is too long for any of these panes, the other only for the narrower ones.
    for name in ["long", "fold"] {
        let mut frames = FrameLoop::launch(&[&format!("{name}/a.rs")], 100, true);
        for columns in [130, 100, 90] {
            let (renders, _) = frames.cost(|frames| {
                frames.ctrl.handle(Intent::NavUp);
                frames.terminal = FrameLoop::terminal(columns);
            });
            assert_eq!(renders, 2, "the folder's, then the new width");
            frames.assert_laid_out_as_drawn(name);
            frames.ctrl.handle(Intent::NavDown);
            frames.settle();
        }
    }
}

/// Wrapping changes how many rows a diff takes without rendering it again.
#[test]
fn a_diff_too_long_when_wrapped_gets_its_columns_back_unwrapped() {
    let mut frames = FrameLoop::launch(&["a.rs", "over.rs"], 100, true);
    let full = frames.width();
    frames.select("over.rs");
    assert_eq!(frames.width(), full);
    for (wrapped, scrollbar) in [(true, 2), (false, 0)] {
        frames.ctrl.handle(Intent::ToggleWrap);
        frames.settle();
        assert_eq!(full - frames.width(), scrollbar, "wrapped: {wrapped}");
        frames.assert_laid_out_as_drawn("over.rs");
    }
    // The same while a render for the wrapped layout is still on its way.
    frames.ctrl.handle(Intent::ToggleWrap);
    frames.settle();
    let seq = frames.ctrl.render_seq();
    frames.ctrl.handle(Intent::ToggleZoom);
    frames.frame();
    assert_eq!(frames.ctrl.render_seq(), seq + 1);
    frames.ctrl.handle(Intent::ToggleWrap);
    frames.settle();
    frames.assert_laid_out_as_drawn("over.rs");
}

/// A second resize before the first one's render is in. The file as it was last laid out says little
/// about whether it needs a scrollbar in the pane there is now.
#[test]
fn a_file_that_fits_after_a_second_resize_has_no_scrollbar() {
    // Forty rows in the first pane. In the last one it fits, but not in the columns a scrollbar leaves.
    let mut frames = FrameLoop::new(&["a.md", "fold.md"], 100);
    frames.select("fold.md");
    assert!(frames.has_scrollbar());
    let (renders, _) = frames.cost(|frames| {
        for columns in [110, 130] {
            frames.terminal = FrameLoop::terminal(columns);
            frames.frame();
        }
    });
    assert_eq!(renders, 2, "one for each size");
    assert!(!frames.has_scrollbar());
    frames.assert_laid_out_as_drawn("fold.md");
}

/// A code file has no left gap and a markdown file has one. Moving between them is no resize either.
#[test]
fn the_left_gap_is_not_taken_for_a_resize() {
    let mut frames = FrameLoop::new(&["long1.md", "long2.rs", "long3.md"], 100);
    let markdown = frames.width();
    let step = |frames: &mut FrameLoop| {
        frames.ctrl.handle(Intent::NavDown);
    };
    assert_eq!(frames.cost(step).0, 1);
    assert_eq!(frames.width(), markdown + 1);
    assert_eq!(frames.select("long3.md"), (1, 1));
    assert_eq!(frames.width(), markdown);
}

/// A resize renders at the new width, whatever is on screen when it happens. Hiding the pane is not
/// a resize, so neither hiding it nor showing it again renders anything.
#[test]
fn a_resize_renders_once_and_hiding_the_pane_renders_nothing() {
    let resize =
        |columns: u16| move |frames: &mut FrameLoop| frames.terminal = FrameLoop::terminal(columns);
    for (first, second) in [("long1.md", "long2.md"), ("short1.md", "short2.md")] {
        let mut frames = FrameLoop::new(&[first, second], 100);
        let narrow = frames.width();
        assert_eq!(frames.cost(resize(130)).0, 1);
        assert!(frames.width() > narrow);

        // Resized while the next file is still rendering.
        let (renders, _) = frames.cost(|frames| {
            frames.ctrl.handle(Intent::NavDown);
            frames.frame();
            frames.terminal = FrameLoop::terminal(100);
        });
        assert_eq!(renders, 2, "the selection, then the new width");
        assert_eq!(frames.width(), narrow);

        // Narrow enough that the tree is all that fits while it has focus.
        assert_eq!(frames.cost(resize(30)), (0, 0), "hidden");
        assert_eq!(frames.width(), 0);
        assert_eq!(frames.cost(resize(100)), (0, 0), "shown again");
        assert_eq!(frames.width(), narrow);
        frames.cost(resize(30));
        assert_eq!(frames.cost(resize(130)).0, 1, "back at another width");
    }
}

/// The same when it has to wait for a line selection to end, and a background git answer comes in
/// before that. With no resize there is nothing to make up for.
#[test]
fn a_resize_during_a_line_selection_is_made_up_for_after_it() {
    for (columns, expected) in [(130, 1), (100, 0)] {
        // Wrapped, it is too long for the first pane and not for the wider one.
        let mut frames = FrameLoop::launch(&["a.rs", "room.rs"], 100, true);
        frames.ctrl.handle(Intent::ToggleWrap);
        frames.select("room.rs");
        assert!(frames.has_scrollbar());
        frames.ctrl.set_background_refresh(true);
        let git_held = Arc::clone(&frames.git_held);
        let git_is_running = git_held.lock().unwrap();
        frames.ctrl.handle_focus_gained();
        frames.ctrl.enter_line_select_at_top();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !frames.ctrl.line_select_active() {
            frames.ctrl.poll();
            assert!(Instant::now() < deadline, "the selection never opens");
            std::thread::sleep(Duration::from_millis(1));
        }
        let held = frames.cost(|frames| {
            frames.terminal = FrameLoop::terminal(columns);
            frames.frame();
            assert!(frames.ctrl.status_refresh_pending());
            drop(git_is_running);
        });
        assert_eq!(held, (0, 0), "nothing moves under the selection");

        let (renders, _) = frames.cost(|frames| frames.ctrl.exit_line_select());
        assert_eq!(renders, expected, "at {columns} columns");
        frames.assert_laid_out_as_drawn("room.rs");
        assert_eq!(frames.has_scrollbar(), columns == 100);
    }
}

/// A width reflow is not a selection change: it must preserve the user's scroll position (a
/// split-bar drag must not yank the pane to the top) and recompute — rather than drop — a committed
/// search (a resize must not silently clear the active highlighting).
#[test]
fn a_width_reflow_preserves_scroll_and_recomputes_a_committed_search() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("doc.md"), "# hi\n").unwrap();
    let widths = Arc::new(Mutex::new(Vec::new()));
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        width_probe_components(Arc::clone(&widths), 50), // 50 lines → scrollable
    );
    await_contains(&mut ctrl, "w=None:doc.md");

    // Measure the pane (width 40, height 10) and land that reflow.
    ctrl.set_content_viewport(40, 10);
    await_contains(&mut ctrl, "w=Some(40):doc.md");

    // Commit a search for a token present in every render, then scroll away from the top.
    ctrl.handle(Intent::OpenSearch);
    for c in "line5".chars() {
        ctrl.handle_prompt_key(key(KeyCode::Char(c)));
    }
    ctrl.handle_prompt_key(key(KeyCode::Enter));
    assert!(
        ctrl.search()
            .map(|s| !s.matches.is_empty())
            .unwrap_or(false),
        "precondition: a committed search with matches"
    );
    ctrl.scroll_to_line(20);
    let scrolled = ctrl.content_scroll();
    assert!(scrolled > 0, "precondition: scrolled away from the top");
    let before_document = ctrl.active_document().unwrap().clone();
    let before_search = ctrl.search().cloned();

    // Resize narrower (a width change) → reflow. Scroll and the committed search must survive.
    ctrl.set_content_viewport(30, 10);
    await_contains(&mut ctrl, "w=Some(30):doc.md");
    assert_eq!(
        ctrl.content_scroll(),
        scrolled,
        "a width reflow must preserve the scroll position, not reset to the top"
    );
    let search = ctrl
        .search()
        .expect("a committed search must survive a width reflow (recomputed, not dropped)");
    assert_eq!(search.query, "line5", "the committed query is unchanged");
    assert!(
        !search.matches.is_empty(),
        "the search is recomputed against the reflowed content"
    );
    let after_document = ctrl.active_document().unwrap();
    assert_ne!(
        after_document.content(),
        before_document.content(),
        "the reflow replaces the active document's rendered body"
    );
    assert_eq!(
        after_document.origin(),
        before_document.origin(),
        "a width reflow retains the render job's captured file identity"
    );
    assert_eq!(
        ctrl.search().map(|state| state.query.as_str()),
        before_search.as_ref().map(|state| state.query.as_str()),
        "the active interaction's committed query survives document replacement"
    );
}

/// A width reflow lands for the ACTIVE preview even while a Search prompt is open on the PINNED
/// preview, and the active side's committed search must still be recomputed against the reflowed
/// body. `refresh_search` routes by `prompt_target`, so a pinned prompt speaks only for the frozen
/// pinned snapshot; taking that branch for an active reflow left the active matches computed against
/// the pre-reflow rendered lines (wrong highlights, `n`/`N` jumping to stale rows).
///
/// The ordering is forced, not raced: `set_content_viewport` dispatches the reflow synchronously,
/// the pinned prompt is opened before any `poll`, and only then is the result drained — so the
/// result provably lands with the pinned prompt open.
#[test]
fn a_width_reflow_recomputes_the_active_search_while_a_pinned_search_prompt_is_open() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("doc.md"), "# hi\n").unwrap();
    let widths = Arc::new(Mutex::new(Vec::new()));
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        width_probe_components(Arc::clone(&widths), 50),
    );
    await_contains(&mut ctrl, "w=None:doc.md");
    ctrl.set_content_viewport(40, 10);
    await_contains(&mut ctrl, "w=Some(40):doc.md");

    // Pin the settled active preview, then commit an ACTIVE search for a token that exists only in
    // the width-40 body, so a recompute is observably different from carrying the stale match over.
    ctrl.pin_active_preview();
    ctrl.handle(Intent::OpenSearch);
    for c in "Some(40)".chars() {
        ctrl.handle_prompt_key(key(KeyCode::Char(c)));
    }
    ctrl.handle_prompt_key(key(KeyCode::Enter));
    assert_eq!(
        ctrl.search().map(|s| s.matches.len()),
        Some(1),
        "precondition: the committed active search matches the width-40 body once"
    );

    // Dispatch the reflow, THEN open a Search prompt on the pinned preview, and only then drain.
    ctrl.set_content_viewport(30, 10);
    // Cycle the focus ring (Tree → Content → Pinned) rather than assuming where a committed search
    // left it; the ring is bounded, so a full lap proves the pinned region is focusable at all.
    for _ in 0..3 {
        if ctrl.focus() == Focus::Pinned {
            break;
        }
        ctrl.handle(Intent::ToggleFocus);
    }
    assert_eq!(
        ctrl.focus(),
        Focus::Pinned,
        "precondition: focus moved to the pinned preview"
    );
    ctrl.handle(Intent::OpenSearch);
    for c in "line".chars() {
        ctrl.handle_prompt_key(key(KeyCode::Char(c)));
    }
    await_contains(&mut ctrl, "w=Some(30):doc.md");

    let active = ctrl
        .active_interaction()
        .search
        .as_ref()
        .expect("the active committed search survives the reflow");
    assert_eq!(active.query, "Some(40)", "the active query is untouched");
    assert!(
        active.matches.is_empty(),
        "the active search must be recomputed against the reflowed body, not left pointing at \
         pre-reflow rendered lines: {:?}",
        active.matches
    );
}

/// A resize only reflows rendered markdown — a non-markdown view (code / plain text) is
/// width-independent here (it h-scrolls, and its delegate manages its own width), so a width change
/// must not re-render it.
#[test]
fn a_width_change_does_not_reflow_non_markdown() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.rs"), "fn main() {}\n").unwrap();
    let widths = Arc::new(Mutex::new(Vec::new()));
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        width_probe_components(Arc::clone(&widths), 5),
    );
    await_contains(&mut ctrl, "w=None:a.rs");

    let before = widths.lock().unwrap().len();
    let seq_before = ctrl.render_seq();
    ctrl.set_content_viewport(50, 10); // width change, but the selection is code, not markdown
    // Synchronous proof of absence; see the height-only case above for why the count alone is not
    // the oracle.
    assert_eq!(
        ctrl.render_seq(),
        seq_before,
        "a resize must not dispatch a re-render for a width-independent view"
    );
    ctrl.poll();
    assert_eq!(
        widths.lock().unwrap().len(),
        before,
        "a resize must not re-render a non-markdown view"
    );
}

/// `w` flips the wrap width handed to glow: fit-to-pane (`Some(width)`, ellipsized table) when
/// wrapped, natural width (`None` → glow's base `-w 0`, full table + horizontal scroll) when
/// unwrapped. Toggling re-renders markdown (preserving view state) rather than only re-laying it out
/// in the Presenter, because the two views come from different glow invocations.
#[test]
fn w_flips_the_markdown_wrap_width_between_fit_and_natural() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("doc.md"), "# hi\n").unwrap();
    let widths = Arc::new(Mutex::new(Vec::new()));
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        width_probe_components(Arc::clone(&widths), 5),
    );
    await_contains(&mut ctrl, "w=None:doc.md"); // initial: pane not measured yet

    ctrl.set_content_viewport(40, 10); // fit view (wrapped default) → glow gets the pane width
    await_contains(&mut ctrl, "w=Some(40):doc.md");

    ctrl.handle(Intent::ToggleWrap); // → wide/unwrapped → glow gets no width (natural `-w 0`)
    await_contains(&mut ctrl, "w=None:doc.md");

    ctrl.handle(Intent::ToggleWrap); // → fit again → glow gets the pane width once more
    await_contains(&mut ctrl, "w=Some(40):doc.md");
}

/// The wrap width a render gets depends on the view it renders, whatever the wrap setting says: only
/// rendered markdown is laid out to it.
#[test]
fn only_a_rendered_markdown_job_carries_the_wrap_width() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.rs"), "x\n").unwrap();
    std::fs::write(dir.path().join("doc.md"), "# hi\n").unwrap();
    let widths = Arc::new(Mutex::new(Vec::new()));
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        width_probe_components(Arc::clone(&widths), 5),
    );
    await_contains(&mut ctrl, "a.rs");
    ctrl.set_content_viewport(40, 10);
    ctrl.handle(Intent::ToggleWrap); // a code file starts unwrapped, so this forces wrap on
    let mut rendered = |intent: Intent| {
        let seen = widths.lock().unwrap().len();
        ctrl.handle(intent);
        let deadline = Instant::now() + Duration::from_secs(5);
        while widths.lock().unwrap().len() == seen {
            assert!(Instant::now() < deadline, "{intent:?} rendered nothing");
            std::thread::sleep(Duration::from_millis(5));
        }
        let widths = widths.lock().unwrap();
        widths[seen]
    };
    assert_eq!(rendered(Intent::Refresh), None, "code");
    assert_eq!(rendered(Intent::NavDown), Some(40), "rendered markdown");
    assert_eq!(rendered(Intent::CycleView), None, "markdown as source");
}

// ---- advisory test-coverage backfill (empanel round 1) ---------------------------------------

/// `toggle_wrap` unconditionally calls `rerender_markdown_reflow`, which is a no-op for a
/// non-markdown selection (the inner mode-guard returns early). Guard against a regression that
/// drops that guard: toggling `w` on a code file must dispatch NO render.
#[test]
fn toggle_wrap_on_a_code_file_dispatches_no_render() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.rs"), "fn main() {}\n").unwrap();
    let widths = Arc::new(Mutex::new(Vec::new()));
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        width_probe_components(Arc::clone(&widths), 5),
    );
    await_contains(&mut ctrl, "w=None:a.rs");
    ctrl.set_content_viewport(50, 10); // code view is width-independent → no reflow
    let before = widths.lock().unwrap().len();
    let seq_before = ctrl.render_seq();
    ctrl.handle(Intent::ToggleWrap); // toggle wrap on a code file
    // Synchronous proof of absence: the seq is bumped inside dispatch before the worker spawns.
    assert_eq!(
        ctrl.render_seq(),
        seq_before,
        "toggling wrap on a code file must not dispatch a render"
    );
    ctrl.poll();
    assert_eq!(
        widths.lock().unwrap().len(),
        before,
        "and no delegate call may land afterwards"
    );
}

/// The worker now calls `render_at_width`, so every non-markdown test double relies on the trait's
/// DEFAULT `render_at_width` forwarding to `render` and ignoring the width. Assert that contract
/// directly on a stub that implements only `render`.
#[test]
fn render_at_width_default_impl_forwards_to_render_ignoring_width() {
    struct DefaultStub;
    impl ContentProvider for DefaultStub {
        fn render(&self, path: &Path, _mode: ViewMode, raw_diff: Option<&str>) -> RenderResult {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            RenderResult {
                content: Text::raw(format!("r:{name}:{}", raw_diff.unwrap_or("-"))),
                notices: Vec::new(),
                source: None,
            }
        }
    }
    let s = DefaultStub;
    let p = Path::new("/x/a.rs");
    let base = s.render(p, ViewMode::SyntaxContent, Some("d"));
    let widthed = s.render_at_width(
        p,
        ViewMode::SyntaxContent,
        Some("d"),
        Some(42),
        None,
        DiffRenderMode::default(),
    );
    assert_eq!(
        flatten(&base.content),
        flatten(&widthed.content),
        "the default render_at_width ignores the width and forwards to render"
    );
}

/// A content provider whose number of `match` lines depends on the wrap width it is handed: the
/// fit (wide) render carries 8, a narrow one carries 2. A resize that narrows the pane therefore
/// SHRINKS the committed-search match count, exercising `recompute_committed_search`'s clamp of the
/// selected ordinal (`current.min(len-1)`) — the path the reflow test with identical tokens can't hit.
struct WidthDependentMatches;
impl ContentProvider for WidthDependentMatches {
    fn render(&self, path: &Path, mode: ViewMode, raw_diff: Option<&str>) -> RenderResult {
        self.render_at_width(path, mode, raw_diff, None, None, DiffRenderMode::default())
    }
    fn render_at_width(
        &self,
        _path: &Path,
        _mode: ViewMode,
        _raw_diff: Option<&str>,
        width: Option<u16>,
        _pane_width: Option<u16>,
        _diff_render_mode: DiffRenderMode,
    ) -> RenderResult {
        let n = match width {
            Some(w) if w >= 40 => 8,
            _ => 2,
        };
        let mut s = format!("header n={n}");
        for _ in 0..n {
            s.push_str("\nmatch here");
        }
        RenderResult {
            content: Text::raw(s),
            notices: Vec::new(),
            source: None,
        }
    }
}

#[test]
fn a_committed_search_ordinal_is_clamped_when_a_reflow_shrinks_the_match_count() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("doc.md"), "# hi\n").unwrap();
    let components = Components {
        providers: Box::new(|_resolved| RootProviders {
            git: Arc::new(NoGit),
            content: Box::new(WidthDependentMatches),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        components,
    );
    await_contains(&mut ctrl, "n=2"); // initial render (pane not measured → narrow branch)

    // Measure a wide pane → fit reflow → 8 match lines.
    ctrl.set_content_viewport(50, 20);
    await_contains(&mut ctrl, "n=8");

    // Commit a search that matches all 8 lines, then advance to the LAST match (ordinal 7).
    ctrl.handle(Intent::OpenSearch);
    for c in "match".chars() {
        ctrl.handle_prompt_key(key(KeyCode::Char(c)));
    }
    ctrl.handle_prompt_key(key(KeyCode::Enter));
    assert_eq!(
        ctrl.search().map(|s| s.matches.len()),
        Some(8),
        "8 matches at the wide width"
    );
    for _ in 0..7 {
        ctrl.handle(Intent::NextMatch);
    }
    assert_eq!(
        ctrl.search().map(|s| s.current),
        Some(7),
        "advanced to the last match"
    );

    // Narrow the pane → reflow to 2 match lines → recompute must clamp the ordinal (7 → 1), never
    // leaving `current` pointing past the end (which navigation would index out of bounds).
    ctrl.set_content_viewport(30, 20);
    await_contains(&mut ctrl, "n=2");
    let s = ctrl
        .search()
        .expect("the committed search survives the reflow");
    assert_eq!(
        s.matches.len(),
        2,
        "the match count shrank on the narrower reflow"
    );
    assert_eq!(
        s.current, 1,
        "the ordinal is clamped to the last valid match (no out-of-bounds)"
    );
    // And navigation on the clamped state does not panic.
    ctrl.handle(Intent::NextMatch);
}

#[test]
fn status_mode_forces_working_tree_file_diff() {
    // Entering `d` on a status file must ask git.diff with Baseline::Head (working tree),
    // even if the session baseline is Base.
    let dir = TempDir::new();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/a.rs"), "a\n").unwrap();

    let mut status = BTreeMap::new();
    status.insert(PathBuf::from("src/a.rs"), Status::Modified);
    let file_diffs = Arc::new(Mutex::new(Vec::new()));
    let dir_diffs = Arc::new(Mutex::new(Vec::new()));
    let git: Arc<dyn GitService> = Arc::new(StatusModeGit {
        status,
        file_diffs: file_diffs.clone(),
        dir_diffs: dir_diffs.clone(),
    });
    let components = Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::clone(&git),
            content: Box::new(EchoDiffContent),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), true),
        Baseline::Base, // session baseline is Base; status mode must still force Head
        components,
    );

    ctrl.handle(Intent::ToggleStatusMode);
    assert!(ctrl.status_mode());

    // Synthetic status tree expands ancestor dirs; land on the status file itself.
    let nodes = ctrl.tree().visible_nodes();
    let file_idx = nodes
        .iter()
        .position(|n| n.path.ends_with("a.rs"))
        .expect("status file should be visible in status mode");
    while ctrl.tree().cursor() != file_idx {
        if ctrl.tree().cursor() < file_idx {
            ctrl.handle(Intent::NavDown);
        } else {
            ctrl.handle(Intent::NavUp);
        }
    }

    // Wait for a file-diff call under status mode.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if !file_diffs.lock().unwrap().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "status mode never requested a file working-tree diff"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let calls = file_diffs.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .any(|(p, b)| p == Path::new("src/a.rs") && *b == Baseline::Head),
        "status mode must diff the file against Head (working tree), got {calls:?}"
    );
    assert_eq!(
        ctrl.selected_view_mode(),
        Some(ViewMode::Diff),
        "status mode forces Diff view"
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(fx) = ctrl.poll() {
            let _ = fx;
        }
        if flatten(ctrl.content()).contains("FILEDIFF:src/a.rs") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "status-mode file diff content never arrived: {}",
            flatten(ctrl.content())
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A Git stub whose directory diff goes on until it is told nobody wants it, the way a folder of
/// thousands of new files does, and so does the diff of `stuck.rs`, the way a git that hangs does.
struct EndlessDiffs {
    root: PathBuf,
    started_tx: mpsc::Sender<()>,
    stopped_tx: mpsc::Sender<PathBuf>,
}
impl EndlessDiffs {
    fn until_superseded(&self, superseded: &dyn Fn() -> bool) -> Option<String> {
        self.started_tx.send(()).expect("test observes the start");
        // Only bounds a failure: the test ends this by moving the selection.
        let give_up = Instant::now() + Duration::from_secs(20);
        while !superseded() {
            if Instant::now() > give_up {
                return Some("never told to stop".into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.stopped_tx
            .send(self.root.clone())
            .expect("test observes the stop");
        None
    }
}
impl GitService for EndlessDiffs {
    fn status(&self) -> BTreeMap<PathBuf, Status> {
        ["src/a.rs", "src/b.rs", "src/stuck.rs"]
            .map(|path| (PathBuf::from(path), Status::Modified))
            .into()
    }
    fn changed_set(&self, _: Baseline) -> BTreeMap<PathBuf, Status> {
        self.status()
    }
    fn diff(&self, _: &Path, _: Baseline, _full: bool) -> String {
        unreachable!("the worker asks for a diff it can abandon")
    }
    fn diff_unless(
        &self,
        rel: &Path,
        _: Baseline,
        _full: bool,
        superseded: &dyn Fn() -> bool,
    ) -> Option<String> {
        if rel.ends_with("stuck.rs") {
            return self.until_superseded(superseded);
        }
        Some(format!("FILEDIFF:{}", rel.display()))
    }
    fn diff_directory(&self, _: &Path, _: Baseline) -> String {
        unreachable!("the worker asks for a diff it can abandon")
    }
    fn diff_directory_unless(
        &self,
        _: &Path,
        _: Baseline,
        superseded: &dyn Fn() -> bool,
    ) -> Option<String> {
        self.until_superseded(superseded)
    }
}

/// Moving off a folder in the `d` view must stop its diff, not wait behind it: there is one render
/// worker, so the next file could not show until the whole folder had been read. The same goes for a
/// file whose diff hangs. Switching worktree
/// stops it too, and the new root's worker stops for the next selection just as the first one did.
#[test]
fn leaving_a_folder_abandons_its_diff_and_shows_the_next_file() {
    let roots = [TempDir::new(), TempDir::new()];
    for root in &roots {
        common::git(root.path(), &["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::write(root.path().join("src/a.rs"), "a\n").unwrap();
        std::fs::write(root.path().join("src/b.rs"), "b\n").unwrap();
        std::fs::write(root.path().join("src/stuck.rs"), "c\n").unwrap();
    }
    let (started_tx, started_rx) = mpsc::channel();
    let (stopped_tx, stopped_rx) = mpsc::channel();
    let components = Components {
        providers: Box::new(move |resolved| RootProviders {
            git: Arc::new(EndlessDiffs {
                root: resolved.root.clone(),
                started_tx: started_tx.clone(),
                stopped_tx: stopped_tx.clone(),
            }),
            content: Box::new(EchoDiffContent),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(roots[0].path().to_path_buf(), true),
        Baseline::Head,
        components,
    );
    let select = |ctrl: &mut Controller, name: &str, step: Intent| {
        for _ in 0..4 {
            if ctrl.tree().selected().unwrap().path.ends_with(name) {
                return;
            }
            ctrl.handle(step);
        }
        panic!("{name} is not in the tree");
    };
    let await_file = |ctrl: &mut Controller| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ctrl
            .tree()
            .visible_nodes()
            .iter()
            .any(|row| row.path.ends_with("src/a.rs"))
        {
            assert!(Instant::now() < deadline, "the changed files never came");
            ctrl.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let started = || {
        started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the folder's diff is running")
    };
    for (visit, root) in roots.iter().enumerate() {
        if visit > 0 {
            let old_root = ctrl.root().to_path_buf();
            // Every earlier diff has said so by now: the one still running came after them.
            while stopped_rx.try_recv().is_ok() {}
            ctrl.re_root(root.path());
            while stopped_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the old root's folder diff is told to stop")
                != old_root
            {}
            await_file(&mut ctrl); // the new root's status comes in on its own thread
        } else {
            ctrl.handle(Intent::ToggleStatusMode);
        }
        select(&mut ctrl, "src", Intent::NavUp);
        started();
        // Twice in a row, so stopping one diff leaves the worker able to stop the next.
        for file in ["a.rs", "b.rs"] {
            select(&mut ctrl, file, Intent::NavDown);
            await_contains(&mut ctrl, &format!("diff=FILEDIFF:src/{file}"));
            select(&mut ctrl, "src", Intent::NavUp);
            started();
        }
        select(&mut ctrl, "stuck.rs", Intent::NavDown);
        started();
        select(&mut ctrl, "b.rs", Intent::NavUp);
        await_contains(&mut ctrl, "diff=FILEDIFF:src/b.rs");
        select(&mut ctrl, "src", Intent::NavUp);
        started();
    }
}

/// A recording log of `(path, baseline)` for each `GitService::diff` call (a `StatusModeGit`
/// recorder), shared between the stub and the test.
type DiffLog = Arc<Mutex<Vec<(PathBuf, Baseline)>>>;

/// Build a status-mode controller (session baseline = Base) with one modified file `src/a.rs`
/// selected, wired to a `StatusModeGit` whose `file_diffs` log records every diff baseline. Waits
/// until the first working-tree file diff is requested. The returned `TempDir` must outlive the
/// controller.
fn status_mode_ctrl_on_base() -> (Controller, DiffLog, TempDir) {
    let dir = TempDir::new();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/a.rs"), "a\n").unwrap();
    let mut status = BTreeMap::new();
    status.insert(PathBuf::from("src/a.rs"), Status::Modified);
    let file_diffs = Arc::new(Mutex::new(Vec::new()));
    let git: Arc<dyn GitService> = Arc::new(StatusModeGit {
        status,
        file_diffs: file_diffs.clone(),
        dir_diffs: Arc::new(Mutex::new(Vec::new())),
    });
    let components = Components {
        providers: Box::new(move |_r| RootProviders {
            git: Arc::clone(&git),
            content: Box::new(EchoDiffContent),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), true),
        Baseline::Base, // feature-branch baseline: status mode must still force Head
        components,
    );
    ctrl.handle(Intent::ToggleStatusMode);
    let nodes = ctrl.tree().visible_nodes();
    let file_idx = nodes
        .iter()
        .position(|n| n.path.ends_with("a.rs"))
        .expect("status file visible in status mode");
    while ctrl.tree().cursor() != file_idx {
        if ctrl.tree().cursor() < file_idx {
            ctrl.handle(Intent::NavDown);
        } else {
            ctrl.handle(Intent::NavUp);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if !file_diffs.lock().unwrap().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "status mode never requested a file diff"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    (ctrl, file_diffs, dir)
}

/// Poll `ctrl` until `file_diffs` records a NEW call (its length exceeds `from`), or fail.
fn wait_for_new_file_diff(
    ctrl: &mut Controller,
    file_diffs: &DiffLog,
    from: usize,
    what: &str,
) -> Vec<(PathBuf, Baseline)> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if file_diffs.lock().unwrap().len() > from {
            return file_diffs.lock().unwrap().clone();
        }
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn status_mode_resize_reflow_keeps_working_tree_baseline() {
    // Regression (merge of the diff-presentation cycle into git-status mode): on a feature branch
    // (session baseline Base), a RESIZE in status mode must re-render the file diff against Head
    // (working tree). `dispatch_reflow` used to pass `self.baseline`, silently flipping the diff to
    // the merge-base on a resize/wrap; it now forces Head like `dispatch_render`.
    let (mut ctrl, file_diffs, _dir) = status_mode_ctrl_on_base();
    let seen = file_diffs.lock().unwrap().len();
    ctrl.set_content_viewport(40, 20); // width change → rerender_after_resize → dispatch_reflow
    let calls = wait_for_new_file_diff(
        &mut ctrl,
        &file_diffs,
        seen,
        "a status-mode resize never re-rendered the diff",
    );
    assert!(
        calls.iter().all(|(_, b)| *b == Baseline::Head),
        "a status-mode reflow must stay on the working-tree Head baseline, got {calls:?}"
    );
    assert!(ctrl.status_mode(), "the resize must not leave status mode");
}

#[test]
fn cycle_diff_render_in_status_mode_keeps_head_and_stays_in_mode() {
    // Pressing `D` (diff presentation) while git-status mode (`d`) is active must re-render through
    // the worker, keep the working-tree Head diff, and stay in status mode — the two coexist.
    let (mut ctrl, file_diffs, _dir) = status_mode_ctrl_on_base();
    let seen = file_diffs.lock().unwrap().len();
    ctrl.handle(Intent::CycleDiffRender); // → side-by-side; re-renders
    let calls = wait_for_new_file_diff(
        &mut ctrl,
        &file_diffs,
        seen,
        "cycling D in status mode never re-rendered",
    );
    assert!(ctrl.status_mode(), "cycling D must not leave status mode");
    assert!(
        calls.iter().all(|(_, b)| *b == Baseline::Head),
        "D in status mode must keep the working-tree Head diff, got {calls:?}"
    );
}

#[test]
fn status_mode_directory_uses_diff_directory_with_head() {
    let dir = TempDir::new();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/a.rs"), "a\n").unwrap();

    let mut status = BTreeMap::new();
    status.insert(PathBuf::from("src/a.rs"), Status::Modified);
    let file_diffs = Arc::new(Mutex::new(Vec::new()));
    let dir_diffs = Arc::new(Mutex::new(Vec::new()));
    let git: Arc<dyn GitService> = Arc::new(StatusModeGit {
        status,
        file_diffs: file_diffs.clone(),
        dir_diffs: dir_diffs.clone(),
    });
    let components = Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::clone(&git),
            content: Box::new(EchoDiffContent),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), true),
        Baseline::Base,
        components,
    );

    ctrl.handle(Intent::ToggleStatusMode);
    // In changed-only/status synthetic tree, directories are expanded ancestors of status files.
    // Navigate to the `src` directory row if needed.
    let nodes = ctrl.tree().visible_nodes();
    let src_idx = nodes
        .iter()
        .position(|n| n.path.file_name().map(|f| f == "src").unwrap_or(false))
        .expect("src dir should be visible in status mode");
    // Move cursor to src (cursor 0 may already be root-relative first row).
    while ctrl.tree().cursor() != src_idx {
        if ctrl.tree().cursor() < src_idx {
            ctrl.handle(Intent::NavDown);
        } else {
            ctrl.handle(Intent::NavUp);
        }
    }

    // Wait for the directory diff's CONTENT to actually land, not merely for the worker to have
    // been asked. Recording the `diff_directory` call happens on the worker thread; the result is
    // applied only when `poll()` picks it up here — asserting the content immediately after the
    // request races that hand-off. Mirror the file-diff wait loop above and poll until the src
    // directory diff is on screen (which implies its call was made and applied).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        ctrl.poll();
        if flatten(ctrl.content()).contains("DIRDIFF:src") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "status-mode directory diff content never arrived: {}",
            flatten(ctrl.content())
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let calls = dir_diffs.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .any(|(p, b)| p == Path::new("src") && *b == Baseline::Head),
        "directory in status mode must call diff_directory(src, Head), got {calls:?}"
    );
}

/// [`GatedContent`] with a scrollable body: 50 lines `L0`..`L49`, so a go-to-line jump has
/// somewhere to land.
struct GatedLines {
    started_tx: mpsc::Sender<()>,
    release_rx: Arc<Mutex<mpsc::Receiver<()>>>,
}
impl ContentProvider for GatedLines {
    fn render(&self, _path: &Path, _mode: ViewMode, _raw_diff: Option<&str>) -> RenderResult {
        self.started_tx
            .send(())
            .expect("test observes render start");
        self.release_rx
            .lock()
            .expect("release gate")
            .recv()
            .expect("test releases the render");
        let body = (0..50).map(|i| format!("L{i}")).collect::<Vec<_>>();
        RenderResult {
            content: Text::raw(body.join("\n")),
            notices: Vec::new(),
            source: None,
        }
    }
}

/// #180: focus-gain reloads an edited preview, but must not supersede a render that carries a
/// queued go-to-line jump — the jump is keyed to that render's seq and would be silently lost.
/// The gate holds the go-to-line render open, so the focus-gain is forced to arrive while it is
/// in flight (verified to fail with the guard in `preview_refresh` removed).
#[test]
fn focus_gained_defers_the_reload_while_a_go_to_line_render_is_in_flight() {
    let dir = TempDir::new();
    let file = dir.path().join("doc.md"); // rendered markdown, so `:` auto-switches and queues
    std::fs::write(&file, "x\n").unwrap();
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let components = Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::new(NoGit),
            content: Box::new(GatedLines {
                started_tx: started_tx.clone(),
                release_rx: Arc::clone(&release_rx),
            }),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        components,
    );
    // Release the held render and poll until its body (not the `Rendering…` placeholder) is up.
    let land = |ctrl: &mut Controller, release_tx: &mpsc::Sender<()>| {
        release_tx.send(()).expect("release");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !flatten(ctrl.content()).contains("L0") {
            ctrl.poll();
            assert!(Instant::now() < deadline, "render never landed");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    started_rx.recv().expect("the launch render starts");
    land(&mut ctrl, &release_tx);

    // `:30` from rendered markdown: forces source view and queues the jump for THAT render.
    ctrl.handle(Intent::OpenGoToLine);
    ctrl.handle_prompt_key(key(KeyCode::Char('3')));
    ctrl.handle_prompt_key(key(KeyCode::Char('0')));
    ctrl.handle_prompt_key(key(KeyCode::Enter));
    started_rx
        .recv()
        .expect("the go-to-line render is running, held by the gate");

    std::fs::write(&file, "edited elsewhere\n").unwrap();
    let seq = ctrl.render_seq();
    ctrl.handle_focus_gained();
    assert_eq!(
        ctrl.render_seq(),
        seq,
        "the in-flight go-to-line render is not superseded"
    );

    land(&mut ctrl, &release_tx); // the go-to-line render lands
    assert_ne!(
        ctrl.view_state().active.scroll,
        0,
        "the queued jump applied"
    );

    // The edit is not forgotten: the next focus-gain, with nothing in flight, reloads.
    ctrl.handle_focus_gained();
    assert!(
        ctrl.render_seq() > seq,
        "the deferred reload happens next focus"
    );
    started_rx.recv().expect("the reload render starts");
    release_tx.send(()).expect("release the reload");
}

/// The sibling of the go-to-line case: `L` pressed from a transformed view (rendered markdown)
/// switches to source view and queues the line-select entry against THAT render's seq. A
/// focus-gain while it is held in flight must not supersede it, or `L` silently never opens
/// (verified to fail with the `pending_line_select` guard in `preview_refresh` removed).
#[test]
fn focus_gained_defers_the_reload_while_a_line_select_render_is_in_flight() {
    let dir = TempDir::new();
    let file = dir.path().join("doc.md");
    std::fs::write(&file, "x\n").unwrap();
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let components = Components {
        providers: Box::new(move |_resolved| RootProviders {
            git: Arc::new(NoGit),
            content: Box::new(GatedLines {
                started_tx: started_tx.clone(),
                release_rx: Arc::clone(&release_rx),
            }),
        }),
        editor: Box::new(NoEditor),
        clipboard: Box::new(common::RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        common::resolved(dir.path().to_path_buf(), false),
        Baseline::Head,
        components,
    );
    let land = |ctrl: &mut Controller, release_tx: &mpsc::Sender<()>| {
        release_tx.send(()).expect("release");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !flatten(ctrl.content()).contains("L0") {
            ctrl.poll();
            assert!(Instant::now() < deadline, "render never landed");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    started_rx.recv().expect("the launch render starts");
    land(&mut ctrl, &release_tx);

    ctrl.enter_line_select_at_top();
    assert!(
        !ctrl.line_select_active(),
        "precondition: entry is queued, not open"
    );
    started_rx
        .recv()
        .expect("the line-select render is running, held by the gate");

    std::fs::write(&file, "edited elsewhere\n").unwrap();
    let seq = ctrl.render_seq();
    ctrl.handle_focus_gained();
    assert_eq!(
        ctrl.render_seq(),
        seq,
        "the in-flight line-select render is not superseded"
    );

    land(&mut ctrl, &release_tx);
    assert!(ctrl.line_select_active(), "the queued `L` opened");

    // Closing the selection lets the deferred reload through on the next focus.
    ctrl.exit_line_select();
    ctrl.handle_focus_gained();
    assert!(
        ctrl.render_seq() > seq,
        "the deferred reload happens next focus"
    );
    started_rx.recv().expect("the reload render starts");
    release_tx.send(()).expect("release the reload");
}

/// The deletion case of the two above: the file the queued entry waits for disappears, so the
/// focus-gain moves the tree's selection to another file. That must not supersede the held render
/// either, or the jump (or `L`) is lost along with the document it was asked for.
#[test]
fn focus_gained_after_a_deletion_keeps_a_queued_go_to_line_or_line_select() {
    for line_select in [false, true] {
        let dir = TempDir::new();
        let file = dir.path().join("a.md");
        std::fs::write(&file, "x\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "x\n").unwrap();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let components = Components {
            providers: Box::new(move |_resolved| RootProviders {
                git: Arc::new(NoGit),
                content: Box::new(GatedLines {
                    started_tx: started_tx.clone(),
                    release_rx: Arc::clone(&release_rx),
                }),
            }),
            editor: Box::new(NoEditor),
            clipboard: Box::new(common::RecordingClipboard::default()),
            renderers: None,
        };
        let mut ctrl = Controller::new(
            common::resolved(dir.path().to_path_buf(), false),
            Baseline::Head,
            components,
        );
        let land = |ctrl: &mut Controller| {
            release_tx.send(()).expect("release");
            let deadline = Instant::now() + Duration::from_secs(10);
            while !flatten(ctrl.content()).contains("L0") {
                ctrl.poll();
                assert!(Instant::now() < deadline, "render never landed");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        started_rx.recv().expect("the launch render starts");
        land(&mut ctrl);

        if line_select {
            ctrl.enter_line_select_at_top();
        } else {
            ctrl.handle(Intent::OpenGoToLine);
            ctrl.handle_prompt_key(key(KeyCode::Char('3')));
            ctrl.handle_prompt_key(key(KeyCode::Enter));
        }
        started_rx.recv().expect("the queued render is held open");

        std::fs::remove_file(&file).unwrap();
        let seq = ctrl.render_seq();
        ctrl.handle_focus_gained();
        assert!(ctrl.tree().selected().unwrap().path.ends_with("b.md"));
        assert_eq!(ctrl.render_seq(), seq, "line_select={line_select}");

        // No modal is open while the entry is queued, so the tree still takes the wheel. A notch
        // that cannot move must not render either, though the pane is owed one.
        ctrl.set_pane_geometry(PaneGeometry {
            area_width: 100,
            tree_inner: Some(Rect::new(1, 1, 38, 20)),
            content_inner: Some(Rect::new(41, 1, 58, 20)),
            ..Default::default()
        });
        ctrl.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 5,
            row: 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(ctrl.focus(), Focus::Tree, "the wheel reached the tree");
        assert_eq!(ctrl.render_seq(), seq, "the wheel kept the queued entry");

        // Once the entry is used up, nothing holds the preview and the pane follows the tree: when
        // `L` closes, or in the same poll that applied the jump.
        if line_select {
            land(&mut ctrl);
            assert!(ctrl.line_select_active(), "the queued `L` opened");
            assert_eq!(ctrl.render_seq(), seq, "and holds the preview itself");
            ctrl.exit_line_select();
        } else {
            assert_eq!(ctrl.pending_goto_line(), Some(3), "the jump is queued");
            release_tx.send(()).expect("release");
            let deadline = Instant::now() + Duration::from_secs(10);
            while ctrl.pending_goto_line().is_some() {
                ctrl.poll();
                assert!(Instant::now() < deadline, "the jump never applied");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert_eq!(ctrl.render_seq(), seq + 1, "the pane catches up");
        started_rx.recv().expect("the catch-up render starts");
        release_tx.send(()).expect("release the catch-up");
    }
}

/// `L` on a rendered view queues line-select for the source render it dispatches. A modal opened
/// before that render lands owns the keyboard, so the landing must leave it, and any text already
/// typed into it, alone. The gate holds the source render open so the modal is always the newer.
#[test]
fn a_queued_line_select_never_replaces_a_modal_opened_while_its_render_is_in_flight() {
    let openers = [
        Intent::AddAnnotation,
        Intent::ShowAnnotations,
        Intent::OpenFinder,
        Intent::OpenProjectSearch,
        Intent::OpenSearch,
        Intent::ShowHelp,
    ];
    for opener in openers {
        let dir = TempDir::new();
        std::fs::write(dir.path().join("doc.md"), "x\n").unwrap();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let components = Components {
            providers: Box::new(move |_resolved| RootProviders {
                git: Arc::new(NoGit),
                content: Box::new(GatedLines {
                    started_tx: started_tx.clone(),
                    release_rx: Arc::clone(&release_rx),
                }),
            }),
            editor: Box::new(NoEditor),
            clipboard: Box::new(common::RecordingClipboard::default()),
            renderers: None,
        };
        let mut ctrl = Controller::new(
            common::resolved(dir.path().to_path_buf(), false),
            Baseline::Head,
            components,
        );
        started_rx.recv().expect("the launch render starts");
        release_tx.send(()).expect("release the launch render");
        await_contains(&mut ctrl, "L0");

        ctrl.enter_line_select_at_top();
        started_rx.recv().expect("the source render is held open");
        ctrl.handle(opener);
        if opener == Intent::AddAnnotation {
            for c in "note".chars() {
                ctrl.handle_annotation_editor_key(key(KeyCode::Char(c)));
            }
        }
        let modal_open = |c: &Controller| match opener {
            Intent::AddAnnotation => c.annotation_editor().is_some_and(|e| e.text() == "note"),
            Intent::ShowAnnotations => c.annotation_list().is_some(),
            Intent::OpenFinder => c.finder_open(),
            Intent::OpenProjectSearch => c.project_search_open(),
            Intent::OpenSearch => c.prompt_open(),
            Intent::ShowHelp => c.help_open(),
            _ => unreachable!(),
        };
        assert!(
            modal_open(&ctrl),
            "precondition: {opener:?} opened its modal"
        );

        release_tx.send(()).expect("release the source render");
        await_contains(&mut ctrl, "L0");
        assert!(
            modal_open(&ctrl),
            "{opener:?}: the landing render replaced the open modal"
        );
        assert!(!ctrl.line_select_active(), "{opener:?}");
        // Left queued, the entry would hold the preview for good: no reload, no reflow.
        assert!(!ctrl.line_select_pending(), "{opener:?}: the entry stayed");
    }
}
