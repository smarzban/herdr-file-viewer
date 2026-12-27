//! Native Rex terminal integration tests:
//! - `setup rex` lifecycle (`--check`, install, idempotent rerun, key override preservation,
//!   conflict refusal, old Rex API refusal, `config check` rollback, `--uninstall`)
//! - `--print-root` canonical worktree resolution
//! - Controller `Z` host zoom & `W` worktree overlay through `RexCli`
//! - `root_picker::open_args_rex` & `open_viewer_rex`

mod common;

use common::{RecordingClipboard, TempDir, git, resolved};
use file_viewer::config::OpenDirection;
use file_viewer::controller::{
    Components, ContentProvider, Controller, EditorHandoff, EditorOutcome, GitService,
    RenderResult, RootProviders,
};
use file_viewer::git::{Baseline, Status};
use file_viewer::herdr::HerdrCli;
use file_viewer::intent::Intent;
use file_viewer::open_target::{CliAction, parse_args};
use file_viewer::rex::{DetectedHost, RexCli};
use file_viewer::root_picker::{
    Placement, Target, open_args_rex, open_viewer_for_host, open_viewer_rex,
};
use file_viewer::setup_rex::{RexOutput, SetupRexArgs, run_with};
use file_viewer::view_policy::ViewMode;
use ratatui::text::Text;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct StubGit;

impl GitService for StubGit {
    fn status(&self) -> BTreeMap<PathBuf, Status> {
        BTreeMap::new()
    }
    fn changed_set(&self, _baseline: Baseline) -> BTreeMap<PathBuf, Status> {
        BTreeMap::new()
    }
    fn diff(&self, _path: &Path, _baseline: Baseline, _full: bool) -> String {
        String::new()
    }
    fn diff_directory(&self, _rel_dir: &Path, _baseline: Baseline) -> String {
        String::new()
    }
}

struct StubContent;

impl ContentProvider for StubContent {
    fn render(&self, _path: &Path, _mode: ViewMode, _diff: Option<&str>) -> RenderResult {
        RenderResult {
            content: Text::raw("ok"),
            notices: Vec::new(),
            source: Some(vec!["ok".into()]),
        }
    }
}

#[derive(Default)]
struct StubEditor;

impl EditorHandoff for StubEditor {
    fn open(&mut self, _file: &Path) -> EditorOutcome {
        EditorOutcome::NoTakeover
    }
}

// ---- Controller + RexCli tests (Z zoom & W worktree overlay) ------------------------

struct RecordingRex {
    calls: Arc<Mutex<Vec<Vec<String>>>>,
    replies: HashMap<String, String>,
}

impl RecordingRex {
    fn new() -> (Self, Arc<Mutex<Vec<Vec<String>>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                calls: Arc::clone(&calls),
                replies: HashMap::new(),
            },
            calls,
        )
    }

    fn with_replies(replies: HashMap<String, String>) -> (Self, Arc<Mutex<Vec<Vec<String>>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                calls: Arc::clone(&calls),
                replies,
            },
            calls,
        )
    }
}

impl RexCli for RecordingRex {
    fn run_json(&self, args: &[&str]) -> io::Result<String> {
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let key = owned.join(" ");
        self.calls.lock().unwrap().push(owned);
        if let Some(reply) = self.replies.get(&key) {
            return Ok(reply.clone());
        }
        if args.first().copied() == Some("zoom") {
            return Ok(String::new());
        }
        Err(io::Error::other(format!("unexpected rex call: {key}")))
    }
}

fn controller_with_rex(
    root: &Path,
    is_git_repo: bool,
    rex: RecordingRex,
    session_id: Option<&str>,
    block_id: Option<&str>,
) -> Controller {
    let components = Components {
        providers: Box::new(move |_| RootProviders {
            git: Arc::new(StubGit),
            content: Box::new(StubContent),
        }),
        editor: Box::new(StubEditor),
        clipboard: Box::new(RecordingClipboard::default()),
        renderers: None,
    };
    let mut ctrl = Controller::new(
        resolved(root.to_path_buf(), is_git_repo),
        Baseline::Head,
        components,
    );
    ctrl.set_rex_host(
        Box::new(rex),
        session_id.map(str::to_string),
        block_id.map(str::to_string),
    );
    ctrl
}

#[test]
fn host_zoom_in_rex_calls_rex_zoom_on_and_restores_on_close_pane_zoom_and_teardown() {
    let dir = TempDir::new();
    fs::write(dir.path().join("hello.rs"), "fn main() {}\n").unwrap();
    let (rex, calls) = RecordingRex::new();
    let mut ctrl =
        controller_with_rex(dir.path(), false, rex, Some("session:s1"), Some("block:b1"));

    // 1. Z toggles zoom on and off.
    ctrl.handle(Intent::OpenFullscreen);
    assert!(ctrl.view_state().zoomed, "Z zooms the active file");
    ctrl.handle(Intent::OpenFullscreen);
    assert!(!ctrl.view_state().zoomed, "second Z restores split");

    // 2. Z followed by Close (`Esc`/`q`) releases Rex zoom, and a second Close quits cleanly.
    ctrl.handle(Intent::OpenFullscreen);
    let unzoom_effects = ctrl.handle(Intent::Close);
    assert!(
        !unzoom_effects.quit,
        "first Close peels zoom before quitting"
    );
    assert!(!ctrl.view_state().zoomed, "Close leaves zoom");
    let quit_effects = ctrl.handle(Intent::Close);
    assert!(
        quit_effects.quit,
        "second Close from split quits the viewer"
    );

    // 3. Z followed by lowercase `z` (ToggleZoom) releases Rex zoom.
    ctrl.handle(Intent::OpenFullscreen);
    ctrl.handle(Intent::ToggleZoom);
    assert!(!ctrl.view_state().zoomed, "z leaves zoom");

    // 4. Z followed by unconditional teardown (`leave_host_zoom`, e.g. on terminal I/O error)
    // releases Rex zoom.
    ctrl.handle(Intent::OpenFullscreen);
    ctrl.leave_host_zoom();

    let recorded = calls.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            vec!["zoom".to_string(), "--on".to_string()],
            vec!["zoom".to_string(), "--off".to_string()],
            vec!["zoom".to_string(), "--on".to_string()],
            vec!["zoom".to_string(), "--off".to_string()],
            vec!["zoom".to_string(), "--on".to_string()],
            vec!["zoom".to_string(), "--off".to_string()],
            vec!["zoom".to_string(), "--on".to_string()],
            vec!["zoom".to_string(), "--off".to_string()],
        ]
    );
}

#[test]
fn rex_worktree_picker_shows_agent_badges_and_preselects_active_worktree() {
    let base = TempDir::new();
    let main_wt = base.path().join("main-repo");
    let feat_wt = base.path().join("feat-wt");
    fs::create_dir_all(&main_wt).unwrap();
    git(&main_wt, &["init", "-q", "-b", "main"]);
    git(&main_wt, &["config", "user.email", "t@example.com"]);
    git(&main_wt, &["config", "user.name", "Test"]);
    fs::write(main_wt.join("a.txt"), "hello\n").unwrap();
    git(&main_wt, &["add", "-A"]);
    git(&main_wt, &["commit", "-q", "-m", "init"]);
    git(
        &main_wt,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/x",
            feat_wt.to_str().unwrap(),
            "main",
        ],
    );
    let feat_sub = feat_wt.join("nested");
    fs::create_dir_all(&feat_sub).unwrap();
    let feat_sub_canon = feat_sub.canonicalize().unwrap();

    let mut replies = HashMap::new();
    replies.insert(
        "block ls --json -s session:s1".into(),
        r#"{"blocks":[
            {"block_id":"block:viewer","flavor":"com.superlogical.terminal.shell","placement":"placed"},
            {"block_id":"block:agent","flavor":"com.superlogical.terminal.shell","placement":"placed"}
        ]}"#
        .into(),
    );
    replies.insert(
        "block call -b block:agent -s session:s1 program_status".into(),
        r#"{"records":[{"state":"working"}]}"#.into(),
    );
    replies.insert(
        "block call -b block:agent -s session:s1 process".into(),
        format!(
            "{{\"foreground\":{{\"cwd\":{}}}}}",
            serde_json::to_string(&feat_sub_canon.to_string_lossy()).unwrap()
        ),
    );
    let (rex, calls) = RecordingRex::with_replies(replies);
    let mut ctrl = controller_with_rex(
        &main_wt,
        true,
        rex,
        Some("session:s1"),
        Some("block:viewer"),
    );

    // Zoom before pressing W so we also prove completing a worktree switch releases Rex zoom.
    ctrl.handle(Intent::OpenFullscreen);
    ctrl.handle(Intent::SwitchWorktree);
    let view = ctrl.view_state();
    let picker = view.picker.expect("picker opens on W");
    assert_eq!(picker.rows.len(), 2);
    let feat_idx = picker
        .rows
        .iter()
        .position(|r| r.branch.as_deref() == Some("feat/x"))
        .expect("feat/x row present");
    assert_eq!(
        picker.cursor, feat_idx,
        "picker must pre-select the worktree hosting the working Rex agent"
    );
    assert_eq!(picker.rows[feat_idx].agent.as_deref(), Some("working"));

    // Pressing Enter switches to feat/x and releases Rex zoom.
    ctrl.handle(Intent::Activate);
    assert!(ctrl.view_state().picker.is_none());
    assert!(
        calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == &vec!["zoom".to_string(), "--off".to_string()]),
        "switching worktrees from a zoomed Rex pane must call `zoom --off`"
    );
}

struct RecordingHerdr(Arc<Mutex<Vec<Vec<String>>>>);

impl HerdrCli for RecordingHerdr {
    fn run(&self, args: &[&str]) -> io::Result<()> {
        self.0
            .lock()
            .unwrap()
            .push(args.iter().map(|s| s.to_string()).collect());
        Ok(())
    }

    fn run_json(&self, args: &[&str]) -> io::Result<String> {
        self.0
            .lock()
            .unwrap()
            .push(args.iter().map(|s| s.to_string()).collect());
        Ok("[]".into())
    }
}

// ---- Root picker Rex argv & host-isolation tests ------------------------------------

#[test]
fn root_picker_rex_args_cover_split_tab_open_file_neutral_cwd_and_host_isolation() {
    let target = Target {
        root: PathBuf::from("/tmp/repo"),
        file: Some(PathBuf::from("/tmp/repo/src/lib.rs")),
    };
    let exe = Path::new("/usr/local/bin/file-viewer");
    let home = Path::new("/home/alice");

    let split = open_args_rex(
        &target,
        Placement::Split(OpenDirection::Down),
        exe,
        Some("block:abc"),
        Some(home),
    )
    .unwrap();
    assert_eq!(
        split,
        vec![
            "split",
            "--shell=none",
            "--split",
            "below",
            "-b",
            "block:abc",
            "--cwd",
            "/home/alice",
            "--label",
            "Files",
            "--env",
            "FILE_VIEWER_ROOT=/tmp/repo",
            "--env",
            "FILE_VIEWER_OPEN=/tmp/repo/src/lib.rs",
            "--",
            "/usr/local/bin/file-viewer",
        ]
    );

    // Unsafe flag-like anchor is dropped instead of injected into argv.
    let safe = open_args_rex(
        &Target {
            root: PathBuf::from("/tmp/repo"),
            file: None,
        },
        Placement::Split(OpenDirection::Right),
        exe,
        Some("--evil"),
        None,
    )
    .unwrap();
    assert!(!safe.contains(&"-b".to_string()));
    assert!(safe.contains(&"right".to_string()));

    let tab = open_args_rex(
        &Target {
            root: PathBuf::from("/tmp/repo"),
            file: None,
        },
        Placement::Tab,
        exe,
        Some("block:abc"),
        Some(home),
    )
    .unwrap();
    assert_eq!(
        tab,
        vec![
            "run",
            "--shell=none",
            "--cwd",
            "/home/alice",
            "--label",
            "Files",
            "--env",
            "FILE_VIEWER_ROOT=/tmp/repo",
            "--",
            "/usr/local/bin/file-viewer",
        ]
    );

    let (rex, rex_calls) =
        RecordingRex::with_replies(HashMap::from([(tab.join(" "), String::new())]));
    open_viewer_rex(
        &rex,
        &Target {
            root: PathBuf::from("/tmp/repo"),
            file: None,
        },
        Placement::Tab,
        exe,
        None,
        Some(home),
    )
    .unwrap();
    assert_eq!(rex_calls.lock().unwrap().len(), 1);

    // Host dispatch: Standalone must NOT invoke herdr or Rex.
    let herdr_calls = Arc::new(Mutex::new(Vec::new()));
    let herdr = RecordingHerdr(Arc::clone(&herdr_calls));
    let (rex2, rex2_calls) =
        RecordingRex::with_replies(HashMap::from([(tab.join(" "), String::new())]));
    let plain_target = Target {
        root: PathBuf::from("/tmp/repo"),
        file: None,
    };
    let standalone_err = open_viewer_for_host(
        DetectedHost::Standalone,
        &herdr,
        &rex2,
        &plain_target,
        Placement::Tab,
        exe,
        None,
        Some(home),
    )
    .unwrap_err();
    assert!(standalone_err.contains("herdr or Rex"), "{standalone_err}");
    assert!(herdr_calls.lock().unwrap().is_empty());
    assert!(rex2_calls.lock().unwrap().is_empty());

    // Host dispatch: Rex calls Rex only; Herdr calls Herdr only.
    open_viewer_for_host(
        DetectedHost::Rex,
        &herdr,
        &rex2,
        &plain_target,
        Placement::Tab,
        exe,
        None,
        Some(home),
    )
    .unwrap();
    assert!(herdr_calls.lock().unwrap().is_empty());
    assert_eq!(rex2_calls.lock().unwrap().len(), 1);

    open_viewer_for_host(
        DetectedHost::Herdr,
        &herdr,
        &rex2,
        &plain_target,
        Placement::Tab,
        exe,
        None,
        Some(home),
    )
    .unwrap();
    assert_eq!(herdr_calls.lock().unwrap().len(), 1);
    assert_eq!(rex2_calls.lock().unwrap().len(), 1);
}

// ---- CLI arg parsing for setup rex & --print-root -----------------------------------

#[test]
fn parse_args_recognizes_setup_rex_and_print_root() {
    assert_eq!(
        parse_args(["setup", "rex", "--check"]),
        CliAction::SetupRex(SetupRexArgs {
            check: true,
            ..Default::default()
        })
    );
    assert_eq!(
        parse_args([
            "setup",
            "rex",
            "--split-key",
            "alt+v",
            "--at-tab-key=none",
            "--no-reload",
        ]),
        CliAction::SetupRex(SetupRexArgs {
            no_reload: true,
            split_key: Some("alt+v".into()),
            at_tab_key: Some("none".into()),
            ..Default::default()
        })
    );
    assert_eq!(
        parse_args(["--print-root", "/tmp/some-dir"]),
        CliAction::PrintRoot(Some(PathBuf::from("/tmp/some-dir")))
    );
    assert_eq!(
        parse_args(["--print-root=/tmp/other"]),
        CliAction::PrintRoot(Some(PathBuf::from("/tmp/other")))
    );
    assert_eq!(parse_args(["--print-root"]), CliAction::PrintRoot(None));
    assert_eq!(
        parse_args(["--print-root=-dash-dir"]),
        CliAction::PrintRoot(Some(PathBuf::from("-dash-dir")))
    );
}

// ---- `setup rex` lifecycle tests (cross-platform via run_with) ----------------------

#[test]
fn setup_rex_install_rerun_conflict_rollback_and_uninstall() {
    let dir = TempDir::new();
    let config = dir.path().join("rex/init.lua");
    let managed = dir.path().join("rex/file-viewer.lua");
    let bin = dir.path().join("bin/file-viewer");

    let calls: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let fail_check = Rc::new(RefCell::new(false));
    let diag_only_error = Rc::new(RefCell::new(false));
    let timeout_check = Rc::new(RefCell::new(false));
    let concurrent_init_edit: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let seen_managed_during_check: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let user_bindings: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let api_rev = Rc::new(RefCell::new(31u64));

    let make_host = || {
        let calls = Rc::clone(&calls);
        let fail_check = Rc::clone(&fail_check);
        let diag_only_error = Rc::clone(&diag_only_error);
        let timeout_check = Rc::clone(&timeout_check);
        let concurrent_init_edit = Rc::clone(&concurrent_init_edit);
        let seen_managed_during_check = Rc::clone(&seen_managed_during_check);
        let user_bindings = Rc::clone(&user_bindings);
        let api_rev = Rc::clone(&api_rev);
        let managed_ref = managed.clone();
        let config_ref = config.clone();
        move |args: &[&str]| -> io::Result<RexOutput> {
            calls.borrow_mut().push(args.join(" "));
            match args {
                ["version"] => {
                    let rev = *api_rev.borrow();
                    Ok(RexOutput {
                        ok: true,
                        stdout: format!("rex 1.0.1\napi: revision {rev} (supports 0 to {rev})\n"),
                        stderr: String::new(),
                    })
                }
                ["keymap", "--json"] => {
                    let mut items = user_bindings.borrow().clone();
                    if let Ok(text) = fs::read_to_string(&managed_ref) {
                        for line in text.lines() {
                            if let Some(rest) = line.strip_prefix("rex.bind(\"")
                                && let Some((k, rest)) = rest.split_once("\", \"")
                                && let Some(act) = rest.strip_suffix("\")")
                            {
                                items.push(format!(
                                    r#"{{"keys":["{k}"],"action":"{act}","source":"file-viewer.lua:1"}}"#
                                ));
                            }
                        }
                    }
                    Ok(RexOutput {
                        ok: true,
                        stdout: format!(r#"{{"bindings":[{}]}}"#, items.join(",")),
                        stderr: String::new(),
                    })
                }
                ["config", "check"] => {
                    *seen_managed_during_check.borrow_mut() = fs::read_to_string(&managed_ref).ok();
                    if let Some(edit) = concurrent_init_edit.borrow_mut().take() {
                        fs::write(&config_ref, edit).unwrap();
                    }
                    if *timeout_check.borrow() {
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "rex config check timed out",
                        ))
                    } else if *diag_only_error.borrow() {
                        // Exit 0 (`ok: true`) with an error diagnostic in JSON must still trigger rollback.
                        Ok(RexOutput {
                            ok: true,
                            stdout:
                                r#"{"diagnostics":[{"severity":"error","message":"zero-exit error"}]}"#
                                    .into(),
                            stderr: String::new(),
                        })
                    } else if *fail_check.borrow() {
                        Ok(RexOutput {
                            ok: false,
                            stdout:
                                r#"{"diagnostics":[{"severity":"error","message":"syntax error"}]}"#
                                    .into(),
                            stderr: String::new(),
                        })
                    } else {
                        Ok(RexOutput {
                            ok: true,
                            stdout: r#"{"diagnostics":[]}"#.into(),
                            stderr: String::new(),
                        })
                    }
                }
                ["config", "reload"] => Ok(RexOutput {
                    ok: true,
                    stdout: r#"{"generation":2}"#.into(),
                    stderr: String::new(),
                }),
                other => Err(io::Error::other(format!("unexpected: {other:?}"))),
            }
        }
    };

    // Seed init.lua with real user config lines so we prove both install and uninstall preserve it.
    let initial_user_init = "-- user rex config\nrex.bind(\"alt+t\", \"tsk\")\n";
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, initial_user_init).unwrap();

    // 1. `--check` reports unbound without calling rex.
    let mut out = Vec::new();
    let mut err_buf = Vec::new();
    run_with(
        &SetupRexArgs {
            check: true,
            ..Default::default()
        },
        &config,
        &bin,
        &mut make_host(),
        &mut out,
        &mut err_buf,
    )
    .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "unbound\n");
    assert!(calls.borrow().is_empty());

    // 2. Old Rex API revision refused cleanly with init.lua untouched.
    *api_rev.borrow_mut() = 9;
    let err = run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut make_host(),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("revision 9"));
    assert!(!managed.exists());
    assert_eq!(fs::read_to_string(&config).unwrap(), initial_user_init);
    *api_rev.borrow_mut() = 31;

    // 3. Key conflicts refused cleanly:
    //    - modifier alias (`option+f` collides with default `alt+f`)
    //    - reversed modifier order (`shift+alt+f` collides with default `alt+shift+f`)
    //    - unrelated file named `file-viewer.lua` in another directory is NOT exempted on
    //      first install!
    user_bindings.borrow_mut().push(
        r#"{"keys":["option+f"],"action":"pane.find","source":"/dotfiles/plugins/file-viewer.lua:4"}"#
            .into(),
    );
    let err = run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut make_host(),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("alt+f is already bound"), "{err}");
    assert!(err.to_string().contains("--split-key"), "{err}");
    assert!(!managed.exists());

    user_bindings
        .borrow_mut()
        .push(r#"{"keys":["shift+alt+f"],"action":"pane.tab","source":"init.lua:7"}"#.into());
    let err = run_with(
        &SetupRexArgs {
            split_key: Some("alt+v".into()),
            ..Default::default()
        },
        &config,
        &bin,
        &mut make_host(),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("alt+shift+f is already bound"),
        "{err}"
    );
    assert!(err.to_string().contains("--tab-key"), "{err}");
    assert!(!managed.exists());
    // Clear the tab conflict so we can test custom overrides cleanly below.
    user_bindings.borrow_mut().pop();

    // 4. First-time install rollback when `config check` returns Err (timeout): init.lua restored!
    *timeout_check.borrow_mut() = true;
    let err = run_with(
        &SetupRexArgs {
            split_key: Some("alt+v".into()),
            ..Default::default()
        },
        &config,
        &bin,
        &mut make_host(),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("restored previous files"), "{err}");
    assert!(
        !managed.exists(),
        "managed module must be removed on first-install timeout rollback"
    );
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        initial_user_init,
        "init.lua must be restored verbatim on first-install timeout rollback"
    );
    *timeout_check.borrow_mut() = false;

    // 5. Override keys (`--split-key`, `--tab-key`, `--at-key`, AND `--at-tab-key none`) succeeds,
    // writes managed Lua + init.lua, and reloads Rex.
    calls.borrow_mut().clear();
    let mut out = Vec::new();
    run_with(
        &SetupRexArgs {
            split_key: Some("alt+v".into()),
            tab_key: Some("alt+g".into()),
            at_key: Some("alt+p".into()),
            at_tab_key: Some("none".into()),
            ..Default::default()
        },
        &config,
        &bin,
        &mut make_host(),
        &mut out,
        &mut Vec::new(),
    )
    .unwrap();
    let summary = String::from_utf8(out).unwrap();
    assert!(summary.contains("alt+v split"), "{summary}");
    assert!(summary.contains("alt+g window"), "{summary}");
    assert!(summary.contains("alt+p open at"), "{summary}");
    assert!(!summary.contains("open at (window)"), "{summary}");
    assert_eq!(
        calls.borrow().as_slice(),
        &["version", "keymap --json", "config check", "config reload",],
        "normal setup must run config check then config reload"
    );
    let managed_v1 = fs::read_to_string(&managed).unwrap();
    // Verify bindings (with disabled at_tab_key omitted!) AND every Lua helper/action body.
    assert!(managed_v1.contains("rex.bind(\"alt+v\", \"file_viewer_split\")"));
    assert!(managed_v1.contains("rex.bind(\"alt+g\", \"file_viewer_tab\")"));
    assert!(managed_v1.contains("rex.bind(\"alt+p\", \"file_viewer_at\")"));
    assert!(
        !managed_v1.contains("file_viewer_at_tab\")\n"),
        "disabled --at-tab-key none must omit rex.bind for file_viewer_at_tab"
    );
    assert!(managed_v1.contains("if w.label == VIEWER_LABEL then"));

    let fn_block = |header: &str| -> String {
        let start = managed_v1
            .find(header)
            .unwrap_or_else(|| panic!("missing Lua helper {header}"));
        let rest = &managed_v1[start..];
        let end = rest.find("\nend\n").unwrap_or(rest.len());
        rest[..end].to_string()
    };
    let viewer_block_fn = fn_block("local function viewer_block(");
    assert!(
        viewer_block_fn.contains("local opts = { command = argv }"),
        "{viewer_block_fn}"
    );
    assert!(
        viewer_block_fn.contains("local neutral = home_dir()"),
        "{viewer_block_fn}"
    );
    assert!(
        viewer_block_fn.contains("opts.cwd = neutral"),
        "{viewer_block_fn}"
    );
    assert!(
        viewer_block_fn.contains("opts.env = env"),
        "{viewer_block_fn}"
    );
    assert!(
        viewer_block_fn.contains("options = opts"),
        "{viewer_block_fn}"
    );

    assert!(
        managed_v1.contains(&format!(
            "local FV_BIN = \"{}\"",
            bin.display().to_string().replace('\\', "\\\\")
        )),
        "{managed_v1}"
    );
    let picker_fn = fn_block("local function open_picker_layer(");
    assert!(
        picker_fn.contains("FILE_VIEWER_PICK_PLACEMENT = placement"),
        "{picker_fn}"
    );
    assert!(
        picker_fn.contains("env.FILE_VIEWER_REX_ANCHOR = block_id"),
        "{picker_fn}"
    );
    assert!(picker_fn.contains("rex.session.new_layer"), "{picker_fn}");
    assert!(
        picker_fn.contains("layout = viewer_block(PICKER_LABEL, { FV_BIN, \"--pick-root\" }, env)"),
        "{picker_fn}"
    );

    let action_block = |name: &str| -> String {
        let marker = format!("name = \"{name}\"");
        let start = managed_v1
            .find(&marker)
            .unwrap_or_else(|| panic!("missing action {name}"));
        let rest = &managed_v1[start..];
        let end = rest
            .find("\n}}\n")
            .or_else(|| rest.find("\n}\n"))
            .unwrap_or(rest.len());
        rest[..end].to_string()
    };
    let split_blk = action_block("file_viewer_split");
    assert!(split_blk.contains("rex.session.new_split"), "{split_blk}");
    assert!(split_blk.contains("anchor_id = block_id"), "{split_blk}");
    assert!(split_blk.contains("FILE_VIEWER_ROOT = root"), "{split_blk}");
    assert!(
        split_blk.contains("layout = viewer_block(VIEWER_LABEL, { FV_BIN }, env)"),
        "{split_blk}"
    );
    let tab_blk = action_block("file_viewer_tab");
    assert!(tab_blk.contains("find_viewer_for_root"), "{tab_blk}");
    assert!(tab_blk.contains("rex.session.new_window"), "{tab_blk}");
    assert!(tab_blk.contains("window_label = VIEWER_LABEL"), "{tab_blk}");
    assert!(tab_blk.contains("FILE_VIEWER_ROOT = root"), "{tab_blk}");
    assert!(
        tab_blk.contains("layout = viewer_block(VIEWER_LABEL, { FV_BIN }, env)"),
        "{tab_blk}"
    );
    let at_blk = action_block("file_viewer_at");
    assert!(
        at_blk.contains("open_picker_layer(ctx, \"split\")"),
        "{at_blk}"
    );
    assert!(
        !at_blk.contains("open_picker_layer(ctx, \"tab\")"),
        "{at_blk}"
    );
    let at_tab_blk = action_block("file_viewer_at_tab");
    assert!(
        at_tab_blk.contains("open_picker_layer(ctx, \"tab\")"),
        "{at_tab_blk}"
    );
    assert!(
        !at_tab_blk.contains("open_picker_layer(ctx, \"split\")"),
        "{at_tab_blk}"
    );

    // 6. `--check` now reports bound.
    let mut out = Vec::new();
    run_with(
        &SetupRexArgs {
            check: true,
            ..Default::default()
        },
        &config,
        &bin,
        &mut make_host(),
        &mut out,
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "bound\n");

    // 7. Rerun with `--no-reload` preserves all 4 recorded shortcuts (including `none`) and skips
    // `config reload`.
    calls.borrow_mut().clear();
    run_with(
        &SetupRexArgs {
            no_reload: true,
            ..Default::default()
        },
        &config,
        &bin,
        &mut make_host(),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(fs::read_to_string(&managed).unwrap(), managed_v1);
    assert!(
        !calls.borrow().iter().any(|c| c == "config reload"),
        "--no-reload must not call config reload: {:?}",
        calls.borrow()
    );

    // 8. `config check` returning `ok: true` with an error diagnostic rolls back the modified
    // managed file, skips reload, AND preserves a concurrent user edit made to `init.lua` while
    // `config check` was running (since setup did not modify `init.lua` on this rerun!).
    let concurrent_edit = format!(
        "{}\n-- saved while check ran\n",
        fs::read_to_string(&config).unwrap()
    );
    *concurrent_init_edit.borrow_mut() = Some(concurrent_edit.clone());
    *diag_only_error.borrow_mut() = true;
    calls.borrow_mut().clear();
    let err = run_with(
        &SetupRexArgs {
            at_tab_key: Some("alt+k".into()),
            ..Default::default()
        },
        &config,
        &bin,
        &mut make_host(),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("restored previous files"), "{err}");
    assert!(
        seen_managed_during_check
            .borrow()
            .as_deref()
            .is_some_and(|s| s.contains("rex.bind(\"alt+k\", \"file_viewer_at_tab\")")),
        "new key must actually have been written before config check rejected it"
    );
    assert_eq!(fs::read_to_string(&managed).unwrap(), managed_v1);
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        concurrent_edit,
        "rollback must not clobber concurrent edits to an untouched init.lua"
    );
    assert!(
        !calls.borrow().iter().any(|c| c == "config reload"),
        "failed diagnostic check must not reload Rex"
    );
    *diag_only_error.borrow_mut() = false;

    // 9. `--uninstall` rollback on zero-exit error diagnostic (`ok: true`) AND timeout restores
    // both files without calling reload.
    let init_before = fs::read_to_string(&config).unwrap();
    for (use_timeout, use_diag) in [(false, true), (true, false)] {
        *timeout_check.borrow_mut() = use_timeout;
        *diag_only_error.borrow_mut() = use_diag;
        calls.borrow_mut().clear();
        let err = run_with(
            &SetupRexArgs {
                uninstall: true,
                ..Default::default()
            },
            &config,
            &bin,
            &mut make_host(),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("restored previous files"), "{err}");
        assert_eq!(fs::read_to_string(&managed).unwrap(), managed_v1);
        assert_eq!(fs::read_to_string(&config).unwrap(), init_before);
        assert!(
            !calls.borrow().iter().any(|c| c == "config reload"),
            "failed uninstall check must not reload Rex"
        );
    }
    *timeout_check.borrow_mut() = false;
    *diag_only_error.borrow_mut() = false;

    // 10. `--uninstall` removes managed module and ONLY our require line, preserving user config,
    // reloads Rex, and `--check` is unbound.
    calls.borrow_mut().clear();
    run_with(
        &SetupRexArgs {
            uninstall: true,
            ..Default::default()
        },
        &config,
        &bin,
        &mut make_host(),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap();
    assert!(!managed.exists());
    let init_after_uninstall = fs::read_to_string(&config).unwrap();
    assert!(
        !init_after_uninstall.contains("file-viewer"),
        "uninstall must remove our require line from init.lua: {init_after_uninstall:?}"
    );
    assert!(
        init_after_uninstall.contains("rex.bind(\"alt+t\", \"tsk\")"),
        "uninstall must preserve existing user lines in init.lua: {init_after_uninstall:?}"
    );
    assert!(
        init_after_uninstall.contains("-- saved while check ran"),
        "uninstall must preserve concurrent user lines in init.lua: {init_after_uninstall:?}"
    );
    assert_eq!(
        calls.borrow().as_slice(),
        &["config check", "config reload"],
        "uninstall must validate and reload Rex"
    );
    let mut out = Vec::new();
    run_with(
        &SetupRexArgs {
            check: true,
            ..Default::default()
        },
        &config,
        &bin,
        &mut make_host(),
        &mut out,
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "unbound\n");
}

#[test]
fn setup_rex_refuses_unknown_flags_missing_values_and_unmanaged_user_module() {
    let dir = TempDir::new();
    let config = dir.path().join("rex/init.lua");
    let managed = dir.path().join("rex/file-viewer.lua");
    let bin = dir.path().join("bin/file-viewer");
    fs::create_dir_all(config.parent().unwrap()).unwrap();

    // 1. Mistyped flag (`--chek`) and missing value (`--split-key`) produce usage_error and
    // return Err before making any host call or writing any file.
    for argv in [
        vec!["setup", "rex", "--chek"],
        vec!["setup", "rex", "--split-key"],
    ] {
        let CliAction::SetupRex(parsed) = parse_args(argv.clone()) else {
            panic!("expected SetupRex for {argv:?}");
        };
        assert!(
            parsed.usage_error.is_some(),
            "expected usage_error for {argv:?}"
        );
        let mut called = false;
        let mut host = |_: &[&str]| -> io::Result<RexOutput> {
            called = true;
            unreachable!("host must not be called on usage error")
        };
        let err = run_with(
            &parsed,
            &config,
            &bin,
            &mut host,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(!called);
        assert!(!config.exists());
        assert!(!err.to_string().is_empty());
    }

    // 2. Valid UTF-8 user-owned `file-viewer.lua` (without our marker) is refused on BOTH
    // install and `--uninstall` without modifying either file.
    let user_init = "-- my init\n";
    let user_module = "-- hand-written by user\nreturn {}\n";
    fs::write(&config, user_init).unwrap();
    fs::write(&managed, user_module).unwrap();
    let mut host = |args: &[&str]| -> io::Result<RexOutput> {
        match args {
            ["version"] => Ok(RexOutput {
                ok: true,
                stdout: "rex 1.0.1\napi: revision 31 (supports 0 to 31)\n".into(),
                stderr: String::new(),
            }),
            other => Err(io::Error::other(format!("unexpected: {other:?}"))),
        }
    };
    let install_err = run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut host,
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(
        install_err.to_string().contains("not managed"),
        "{install_err}"
    );
    assert_eq!(fs::read_to_string(&managed).unwrap(), user_module);
    assert_eq!(fs::read_to_string(&config).unwrap(), user_init);

    let uninstall_err = run_with(
        &SetupRexArgs {
            uninstall: true,
            ..Default::default()
        },
        &config,
        &bin,
        &mut host,
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(
        uninstall_err.to_string().contains("not managed"),
        "{uninstall_err}"
    );
    assert_eq!(fs::read_to_string(&managed).unwrap(), user_module);
    assert_eq!(fs::read_to_string(&config).unwrap(), user_init);
}

#[test]
fn setup_rex_refuses_non_utf8_init_or_managed_without_overwriting() {
    let dir = TempDir::new();
    let config = dir.path().join("rex/init.lua");
    let managed = dir.path().join("rex/file-viewer.lua");
    let bin = dir.path().join("bin/file-viewer");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let raw_bytes = b"-- comment with invalid utf-8 \xff\xfe\nrex.bind(\"alt+x\", \"foo\")\n";
    fs::write(&config, raw_bytes).unwrap();

    let mut host = |args: &[&str]| -> io::Result<RexOutput> {
        match args {
            ["version"] => Ok(RexOutput {
                ok: true,
                stdout: "rex 1.0.1\napi: revision 31 (supports 0 to 31)\n".into(),
                stderr: String::new(),
            }),
            ["keymap", "--json"] => Ok(RexOutput {
                ok: true,
                stdout: r#"{"bindings":[]}"#.into(),
                stderr: String::new(),
            }),
            other => Err(io::Error::other(format!("unexpected: {other:?}"))),
        }
    };

    let err = run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut host,
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("could not read"), "{err}");
    assert_eq!(
        fs::read(&config).unwrap(),
        raw_bytes,
        "unreadable non-UTF-8 init.lua must never be overwritten"
    );

    // Also refuse an unreadable non-UTF-8 managed module file without overwriting it.
    fs::write(&config, "-- valid init\n").unwrap();
    fs::write(&managed, raw_bytes).unwrap();
    let err = run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut host,
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("could not read"), "{err}");
    assert_eq!(
        fs::read(&managed).unwrap(),
        raw_bytes,
        "unreadable non-UTF-8 file-viewer.lua must never be overwritten"
    );
}

#[cfg(unix)]
#[test]
fn setup_rex_cli_binary_honors_no_reload_and_normal_reload() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new();
    let config = dir.path().join("rex/init.lua");
    let log = dir.path().join("rex-calls.log");
    let fake_rex = dir.path().join("fake-rex");
    fs::write(
        &fake_rex,
        format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{}'\n\
             case \"$2\" in\n\
               version) printf 'rex 1.0.1\\napi: revision 31 (supports 0 to 31)\\n' ;;\n\
               keymap) printf '{{\"bindings\":[]}}\\n' ;;\n\
               config)\n\
                 case \"$3\" in\n\
                   check) printf '{{\"diagnostics\":[]}}\\n' ;;\n\
                   reload) printf '{{\"generation\":2}}\\n' ;;\n\
                 esac ;;\n\
             esac\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_rex, fs::Permissions::from_mode(0o755)).unwrap();

    // 1. Fresh install via CLI binary with explicit key overrides (`--split-key`, `--tab-key`,
    // `--at-key`, `--at-tab-key none`) and `--no-reload` writes those exact bindings, validates,
    // and skips `config reload`.
    let managed = config.with_file_name("file-viewer.lua");
    let out = Command::new(env!("CARGO_BIN_EXE_file-viewer"))
        .args([
            "setup",
            "rex",
            "--split-key",
            "alt+v",
            "--tab-key",
            "alt+g",
            "--at-key",
            "alt+p",
            "--at-tab-key",
            "none",
            "--no-reload",
        ])
        .env("REX_CONFIG", &config)
        .env("REX_BIN", &fake_rex)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "setup rex --no-reload failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let written_lua = fs::read_to_string(&managed).unwrap();
    assert!(written_lua.contains("rex.bind(\"alt+v\", \"file_viewer_split\")"));
    assert!(written_lua.contains("rex.bind(\"alt+g\", \"file_viewer_tab\")"));
    assert!(written_lua.contains("rex.bind(\"alt+p\", \"file_viewer_at\")"));
    assert!(!written_lua.contains("file_viewer_at_tab\")\n"));
    let logged = fs::read_to_string(&log).unwrap();
    assert!(
        logged.contains("--autostart=false config check"),
        "{logged}"
    );
    assert!(
        !logged.contains("config reload"),
        "--no-reload must NOT invoke config reload: {logged}"
    );

    // 2. Normal `setup rex` invokes `config reload`.
    fs::write(&log, "").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_file-viewer"))
        .args(["setup", "rex"])
        .env("REX_CONFIG", &config)
        .env("REX_BIN", &fake_rex)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "setup rex failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let logged = fs::read_to_string(&log).unwrap();
    assert!(
        logged.contains("--autostart=false config reload"),
        "normal setup rex must invoke config reload: {logged}"
    );

    // 3. `--uninstall --no-reload` removes files and skips `config reload`.
    fs::write(&log, "").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_file-viewer"))
        .args(["setup", "rex", "--uninstall", "--no-reload"])
        .env("REX_CONFIG", &config)
        .env("REX_BIN", &fake_rex)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "setup rex --uninstall --no-reload failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let logged = fs::read_to_string(&log).unwrap();
    assert!(
        logged.contains("--autostart=false config check"),
        "{logged}"
    );
    assert!(
        !logged.contains("config reload"),
        "--uninstall --no-reload must NOT invoke config reload: {logged}"
    );
}

#[cfg(unix)]
#[test]
fn setup_rex_preserves_private_permissions_dotfiles_symlinks_and_atomic_write() {
    use std::io::Read;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = TempDir::new();
    let dotfiles_init = dir.path().join("dotfiles/rex-init.lua");
    let dotfiles_mod = dir.path().join("dotfiles/file-viewer.lua");
    let rex_dir = dir.path().join("config/rex");
    let config = rex_dir.join("init.lua");
    let managed = rex_dir.join("file-viewer.lua");
    let bin = dir.path().join("bin/file-viewer");
    fs::create_dir_all(dotfiles_init.parent().unwrap()).unwrap();
    fs::create_dir_all(&rex_dir).unwrap();
    let original_init = "-- private dotfiles init\n";
    fs::write(&dotfiles_init, original_init).unwrap();
    fs::set_permissions(&dotfiles_init, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&dotfiles_init, &config).unwrap();

    // Hold an open file handle to the original inode across setup: an atomic rename replaces the
    // directory entry with a new inode so the old fd still reads `original_init`, whereas an
    // in-place rewrite would mutate the bytes seen through this handle.
    let mut old_fd = fs::File::open(&dotfiles_init).unwrap();

    let mut host = |args: &[&str]| -> io::Result<RexOutput> {
        match args {
            ["version"] => Ok(RexOutput {
                ok: true,
                stdout: "rex 1.0.1\napi: revision 31 (supports 0 to 31)\n".into(),
                stderr: String::new(),
            }),
            ["keymap", "--json"] => Ok(RexOutput {
                ok: true,
                stdout: r#"{"bindings":[]}"#.into(),
                stderr: String::new(),
            }),
            ["config", "check"] => Ok(RexOutput {
                ok: true,
                stdout: r#"{"diagnostics":[]}"#.into(),
                stderr: String::new(),
            }),
            ["config", "reload"] => Ok(RexOutput {
                ok: true,
                stdout: r#"{"generation":2}"#.into(),
                stderr: String::new(),
            }),
            other => Err(io::Error::other(format!("unexpected: {other:?}"))),
        }
    };

    run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut host,
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap();

    // Symlink must still be a symlink pointing to the dotfiles file.
    assert!(
        fs::symlink_metadata(&config)
            .unwrap()
            .file_type()
            .is_symlink(),
        "setup rex must preserve symlinked init.lua"
    );
    // Open fd to pre-update inode still reads the original bytes (proves atomic rename).
    let mut old_fd_bytes = String::new();
    old_fd.read_to_string(&mut old_fd_bytes).unwrap();
    assert_eq!(old_fd_bytes, original_init);

    // Target file must have been updated AND retained 0600 permissions.
    let target_body = fs::read_to_string(&dotfiles_init).unwrap();
    assert!(target_body.contains("require(\"file-viewer\")"));
    assert_eq!(
        fs::metadata(&dotfiles_init).unwrap().permissions().mode() & 0o777,
        0o600,
        "init.lua must retain 0600 permissions"
    );
    // Backup must be mode 0600 AND hold the exact original bytes.
    let backup = fs::read_dir(&rex_dir)
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| e.file_name().to_string_lossy().contains(".hfv-backup-"))
        .expect("backup created");
    assert_eq!(
        fs::metadata(backup.path()).unwrap().permissions().mode() & 0o777,
        0o600,
        "backup must be 0600"
    );
    assert_eq!(
        fs::read_to_string(backup.path()).unwrap(),
        original_init,
        "backup must contain the exact original init.lua bytes"
    );

    // Symlinked managed module: a failed uninstall must restore the symlink itself (not detach
    // it into a regular file).
    let managed_body = fs::read_to_string(&managed).unwrap();
    fs::write(&dotfiles_mod, &managed_body).unwrap();
    fs::remove_file(&managed).unwrap();
    symlink(&dotfiles_mod, &managed).unwrap();
    let mut fail_host = |args: &[&str]| -> io::Result<RexOutput> {
        match args {
            ["config", "check"] => Ok(RexOutput {
                ok: false,
                stdout: r#"{"diagnostics":[{"severity":"error","message":"boom"}]}"#.into(),
                stderr: String::new(),
            }),
            other => Err(io::Error::other(format!("unexpected: {other:?}"))),
        }
    };
    let err = run_with(
        &SetupRexArgs {
            uninstall: true,
            ..Default::default()
        },
        &config,
        &bin,
        &mut fail_host,
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("restored previous files"), "{err}");
    assert!(
        fs::symlink_metadata(&managed)
            .unwrap()
            .file_type()
            .is_symlink(),
        "failed uninstall must preserve symlinked file-viewer.lua"
    );
    assert_eq!(fs::read_link(&managed).unwrap(), dotfiles_mod);

    // Failed rollback (replacing `dotfiles_init` with a directory during `config check` makes
    // atomic rename fail with EISDIR on Unix even when tests run as root): error must NOT claim
    // rollback succeeded and must include the backup path for manual recovery.
    let mut make_rollback_fail_host = |args: &[&str]| -> io::Result<RexOutput> {
        match args {
            ["config", "check"] => {
                fs::remove_file(&dotfiles_init).unwrap();
                fs::create_dir(&dotfiles_init).unwrap();
                Ok(RexOutput {
                    ok: false,
                    stdout: r#"{"diagnostics":[{"severity":"error","message":"boom"}]}"#.into(),
                    stderr: String::new(),
                })
            }
            other => Err(io::Error::other(format!("unexpected: {other:?}"))),
        }
    };
    let rollback_err = run_with(
        &SetupRexArgs {
            uninstall: true,
            ..Default::default()
        },
        &config,
        &bin,
        &mut make_rollback_fail_host,
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    let msg = rollback_err.to_string();
    assert!(
        msg.contains("rollback incomplete") && msg.contains(".hfv-backup-"),
        "failed rollback must report incomplete recovery and backup path: {msg}"
    );
    assert!(
        !msg.contains("restored previous files"),
        "failed rollback must not falsely claim previous files were restored: {msg}"
    );
}

#[cfg(unix)]
#[test]
fn e2e_rex_viewer_wires_z_and_w_to_rex_and_ignores_bare_herdr_bin_path() {
    use common::{init_repo_with_commit, viewer_command};
    use expectrl::{Eof, Expect, Session};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let repo = TempDir::new();
    init_repo_with_commit(repo.path());
    let tools = TempDir::new();
    let rex_log = tools.path().join("rex.log");
    let herdr_log = tools.path().join("herdr.log");

    let fake_rex = tools.path().join("fake-rex");
    fs::write(
        &fake_rex,
        format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{}'\n\
             case \"$2\" in\n\
               zoom) exit 0 ;;\n\
               block)\n\
                 case \"$3\" in\n\
                   ls) printf '{{\"blocks\":[{{\"block_id\":\"block:self\",\"flavor\":\"com.superlogical.terminal.shell\",\"placement\":\"placed\"}},{{\"block_id\":\"block:other\",\"flavor\":\"com.superlogical.terminal.shell\",\"placement\":\"placed\"}}]}}\\n' ;;\n\
                   call) printf '{{\"records\":[]}}\\n' ;;\n\
                 esac ;;\n\
             esac\n",
            rex_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_rex, fs::Permissions::from_mode(0o755)).unwrap();

    let fake_herdr = tools.path().join("fake-herdr");
    fs::write(
        &fake_herdr,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
            herdr_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_herdr, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cmd = viewer_command(repo.path());
    cmd.env("REX_SESSION", "session:e2e-rex")
        .env("REX_BLOCK", "block:self")
        .env("REX_BIN", &fake_rex)
        // Bare HERDR_BIN_PATH must NOT steal the host away from Rex.
        .env("HERDR_BIN_PATH", &fake_herdr);

    let mut s = Session::spawn(cmd).expect("spawn viewer in pty");
    s.set_expect_timeout(Some(Duration::from_secs(15)));
    s.expect("seed.txt").expect("tree renders");
    // Z zooms on, Z zooms off, W queries Rex blocks, q closes picker, q quits.
    s.send("Z").unwrap();
    std::thread::sleep(Duration::from_millis(150));
    s.send("Z").unwrap();
    std::thread::sleep(Duration::from_millis(150));
    s.send("W").unwrap();
    s.expect("Switch").expect("worktree picker opens");
    s.send("q").unwrap();
    std::thread::sleep(Duration::from_millis(150));
    s.send("q").unwrap();
    s.expect(Eof).expect("viewer exits cleanly");

    assert!(
        !herdr_log.exists(),
        "bare HERDR_BIN_PATH inside Rex must never invoke herdr"
    );
    let logged = fs::read_to_string(&rex_log).expect("rex was invoked");
    assert!(logged.contains("--autostart=false zoom --on"), "{logged}");
    assert!(logged.contains("--autostart=false zoom --off"), "{logged}");
    assert!(
        logged.contains("--autostart=false block ls --json -s session:e2e-rex"),
        "{logged}"
    );
    assert!(
        logged.contains("-b block:other"),
        "other block must be queried: {logged}"
    );
    assert!(
        !logged.contains("block:self"),
        "viewer must never query its own REX_BLOCK: {logged}"
    );
}

#[cfg(unix)]
#[test]
fn e2e_rex_pick_root_passes_anchor_neutral_cwd_root_and_file() {
    use common::{canon, viewer_command};
    use expectrl::{Eof, Expect, Session};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let home = TempDir::new();
    let proj = home.path().join("proj-rex");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("notes.md"), "# hi\n").unwrap();
    let tools = TempDir::new();
    let split_out = tools.path().join("split-argv.txt");
    let tab_out = tools.path().join("tab-argv.txt");

    let make_fake_rex = |name: &str, out: &Path| {
        let bin = tools.path().join(name);
        fs::write(
            &bin,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", out.display()),
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    };

    // Exercise both the current `FILE_VIEWER_*` env vars and the legacy `HERDR_FILE_VIEWER_*`
    // env vars emitted by older Rex modules so legacy fallback stays proven end-to-end.
    for (anchor_var, placement_var) in [
        ("FILE_VIEWER_REX_ANCHOR", "FILE_VIEWER_PICK_PLACEMENT"),
        (
            "HERDR_FILE_VIEWER_REX_ANCHOR",
            "HERDR_FILE_VIEWER_PICK_PLACEMENT",
        ),
    ] {
        let _ = fs::remove_file(&split_out);
        let _ = fs::remove_file(&tab_out);

        // 1. Split placement picking a file: must pass -b <origin>, --cwd <home>, ROOT, and OPEN.
        let fake_rex_split = make_fake_rex("fake-rex-split", &split_out);
        let mut cmd = viewer_command(home.path());
        cmd.arg("--pick-root")
            .env("HOME", home.path())
            .env("REX_SESSION", "session:e2e")
            .env("REX_BLOCK", "block:picker-layer")
            .env("REX_BIN", &fake_rex_split)
            .env_remove("FILE_VIEWER_REX_ANCHOR")
            .env_remove("HERDR_FILE_VIEWER_REX_ANCHOR")
            .env_remove("FILE_VIEWER_PICK_PLACEMENT")
            .env_remove("HERDR_FILE_VIEWER_PICK_PLACEMENT")
            .env(anchor_var, "block:origin");
        let mut s = Session::spawn(cmd).expect("spawn --pick-root split");
        s.set_expect_timeout(Some(Duration::from_secs(15)));
        s.expect("viewer").expect("picker renders");
        s.send("proj-rex/notes.md\r").unwrap();
        s.expect(Eof).expect("picker exits after split handoff");

        let split_lines: Vec<String> = fs::read_to_string(&split_out)
            .expect("rex split invoked")
            .lines()
            .map(str::to_string)
            .collect();
        let root_canon = canon(&proj);
        let file_canon = canon(&proj.join("notes.md"));
        assert_eq!(split_lines[0], "--autostart=false");
        assert_eq!(split_lines[1], "split");
        assert!(
            split_lines.windows(2).any(|w| w == ["-b", "block:origin"]),
            "{anchor_var}: {split_lines:?}"
        );
        assert!(
            split_lines
                .windows(2)
                .any(|w| w == ["--cwd", &home.path().to_string_lossy()]),
            "{split_lines:?}"
        );
        assert!(
            split_lines.contains(&format!("FILE_VIEWER_ROOT={}", root_canon.display())),
            "{split_lines:?}"
        );
        assert!(
            split_lines.contains(&format!("FILE_VIEWER_OPEN={}", file_canon.display())),
            "{split_lines:?}"
        );

        // 2. Tab (window) placement: must invoke `rex run` with neutral --cwd and ROOT, no `-b`.
        let fake_rex_tab = make_fake_rex("fake-rex-tab", &tab_out);
        let mut cmd = viewer_command(home.path());
        cmd.arg("--pick-root")
            .env("HOME", home.path())
            .env("REX_SESSION", "session:e2e")
            .env("REX_BLOCK", "block:picker-layer")
            .env("REX_BIN", &fake_rex_tab)
            .env_remove("FILE_VIEWER_REX_ANCHOR")
            .env_remove("HERDR_FILE_VIEWER_REX_ANCHOR")
            .env_remove("FILE_VIEWER_PICK_PLACEMENT")
            .env_remove("HERDR_FILE_VIEWER_PICK_PLACEMENT")
            .env(anchor_var, "block:origin")
            .env(placement_var, "tab");
        let mut s = Session::spawn(cmd).expect("spawn --pick-root tab");
        s.set_expect_timeout(Some(Duration::from_secs(15)));
        s.expect("viewer").expect("picker renders");
        s.send("proj-rex\r").unwrap();
        s.expect(Eof).expect("picker exits after tab handoff");

        let tab_lines: Vec<String> = fs::read_to_string(&tab_out)
            .expect("rex run invoked")
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(tab_lines[0], "--autostart=false");
        assert_eq!(tab_lines[1], "run");
        assert!(!tab_lines.contains(&"-b".to_string()), "{tab_lines:?}");
        assert!(
            tab_lines
                .windows(2)
                .any(|w| w == ["--cwd", &home.path().to_string_lossy()]),
            "{tab_lines:?}"
        );
        assert!(
            tab_lines.contains(&format!("FILE_VIEWER_ROOT={}", root_canon.display())),
            "{tab_lines:?}"
        );
    }
}

#[test]
fn print_root_binary_flag_resolves_git_worktree_toplevel() {
    let dir = TempDir::new();
    let repo = dir.path().join("repo");
    let sub = repo.join("a/b/c");
    fs::create_dir_all(&sub).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);

    let out = Command::new(env!("CARGO_BIN_EXE_file-viewer"))
        .args(["--print-root", sub.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    let got = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    assert_eq!(got, repo.canonicalize().unwrap());
}

#[test]
fn setup_rex_migrates_legacy_module_preserves_keys_and_rolls_back_on_error() {
    let dir = TempDir::new();
    let rex_dir = dir.path().join("rex");
    let config = rex_dir.join("init.lua");
    let managed = rex_dir.join("file-viewer.lua");
    let legacy = rex_dir.join("herdr-file-viewer.lua");
    let bin = dir.path().join("bin/file-viewer");
    fs::create_dir_all(&rex_dir).unwrap();

    let legacy_body = "\
-- Managed by herdr-file-viewer setup rex. Rerun `herdr-file-viewer setup rex` to update it.
-- split-key: alt+v
-- tab-key: alt+shift+v
-- at-key: none
-- at-tab-key: alt+shift+d
rex.bind(\"alt+v\", \"file_viewer_split\")
";
    let initial_init = "local keep = true\nrequire(\"herdr-file-viewer\") -- old\n";
    fs::write(&legacy, legacy_body).unwrap();
    fs::write(&config, initial_init).unwrap();

    // Legacy keymap entries reported by Rex before migration must NOT block the upgrade.
    let legacy_keymap = format!(
        r#"{{"bindings":[
            {{"keys":["alt+v"],"action":"file_viewer_split","source":"{}:6"}},
            {{"keys":["alt+shift+v"],"action":"file_viewer_tab","source":"herdr-file-viewer.lua:7"}}
        ]}}"#,
        legacy.display().to_string().replace('\\', "\\\\")
    );

    // 0. `--check` reports `bound` on a working legacy `herdr-file-viewer.lua` install.
    let mut check_out = Vec::new();
    let mut unused_host = |_: &[&str]| -> std::io::Result<RexOutput> {
        panic!("--check must not invoke rex");
    };
    file_viewer::setup_rex::run_with(
        &SetupRexArgs {
            check: true,
            ..Default::default()
        },
        &config,
        &bin,
        &mut unused_host,
        &mut check_out,
        &mut Vec::new(),
    )
    .expect("--check succeeds on legacy install");
    assert_eq!(String::from_utf8_lossy(&check_out).trim(), "bound");

    // 1. Failed `rex config check` rolls back every file, including restoring herdr-file-viewer.lua.
    let mut failing_host = |args: &[&str]| -> std::io::Result<RexOutput> {
        Ok(match args {
            ["version"] => RexOutput {
                ok: true,
                stdout: "rex 1.0.1\napi: revision 31\n".into(),
                stderr: String::new(),
            },
            ["keymap", "--json"] => RexOutput {
                ok: true,
                stdout: legacy_keymap.clone(),
                stderr: String::new(),
            },
            ["config", "check"] => RexOutput {
                ok: false,
                stdout: String::new(),
                stderr: "simulated check failure".into(),
            },
            _ => RexOutput {
                ok: true,
                stdout: String::new(),
                stderr: String::new(),
            },
        })
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    let res = file_viewer::setup_rex::run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut failing_host,
        &mut out,
        &mut err,
    );
    assert!(res.is_err(), "failed check must error");
    assert!(
        legacy.exists(),
        "rollback must restore legacy herdr-file-viewer.lua"
    );
    assert_eq!(fs::read_to_string(&legacy).unwrap(), legacy_body);
    assert!(
        !managed.exists(),
        "rollback must remove new file-viewer.lua"
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), initial_init);

    // 2. Successful migration removes herdr-file-viewer.lua + old require, writes file-viewer.lua
    //    with the preserved custom keys, and adds require("file-viewer").
    let mut ok_host = |args: &[&str]| -> std::io::Result<RexOutput> {
        Ok(match args {
            ["version"] => RexOutput {
                ok: true,
                stdout: "rex 1.0.1\napi: revision 31\n".into(),
                stderr: String::new(),
            },
            ["keymap", "--json"] => RexOutput {
                ok: true,
                stdout: legacy_keymap.clone(),
                stderr: String::new(),
            },
            ["config", "check"] => RexOutput {
                ok: true,
                stdout: r#"{"diagnostics":[]}"#.into(),
                stderr: String::new(),
            },
            _ => RexOutput {
                ok: true,
                stdout: String::new(),
                stderr: String::new(),
            },
        })
    };
    out.clear();
    file_viewer::setup_rex::run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut ok_host,
        &mut out,
        &mut err,
    )
    .expect("migration succeeds");
    assert!(!legacy.exists(), "legacy herdr-file-viewer.lua removed");
    assert!(managed.exists(), "new file-viewer.lua written");
    let new_lua = fs::read_to_string(&managed).unwrap();
    assert!(new_lua.contains("-- split-key: alt+v"), "{new_lua}");
    assert!(new_lua.contains("-- tab-key: alt+shift+v"), "{new_lua}");
    assert!(new_lua.contains("-- at-key: none"), "{new_lua}");
    assert!(new_lua.contains("-- at-tab-key: alt+shift+d"), "{new_lua}");
    assert!(new_lua.contains("FILE_VIEWER_ROOT = root"), "{new_lua}");
    let new_init = fs::read_to_string(&config).unwrap();
    assert!(new_init.contains("local keep = true"), "{new_init}");
    assert!(new_init.contains("require(\"file-viewer\")"), "{new_init}");
    assert!(!new_init.contains("herdr-file-viewer"), "{new_init}");
    assert!(
        String::from_utf8_lossy(&out).contains("Migrated from:"),
        "summary notes migration"
    );
}

#[test]
fn setup_rex_leaves_unmanaged_legacy_file_untouched_and_uninstalls_managed_legacy() {
    let dir = TempDir::new();
    let rex_dir = dir.path().join("rex");
    let config = rex_dir.join("init.lua");
    let legacy = rex_dir.join("herdr-file-viewer.lua");
    let bin = dir.path().join("bin/file-viewer");
    fs::create_dir_all(&rex_dir).unwrap();

    // 1. User-owned herdr-file-viewer.lua (no legacy marker) is never touched on install or uninstall.
    let user_legacy = "-- my own custom module\nreturn {}\n";
    let init_with_user = "require(\"herdr-file-viewer\")\n";
    fs::write(&legacy, user_legacy).unwrap();
    fs::write(&config, init_with_user).unwrap();
    let mut ok_host = |args: &[&str]| -> std::io::Result<RexOutput> {
        Ok(match args {
            ["version"] => RexOutput {
                ok: true,
                stdout: "rex 1.0.1\napi: revision 31\n".into(),
                stderr: String::new(),
            },
            ["keymap", "--json"] => RexOutput {
                ok: true,
                stdout: r#"{"bindings":[]}"#.into(),
                stderr: String::new(),
            },
            ["config", "check"] => RexOutput {
                ok: true,
                stdout: r#"{"diagnostics":[]}"#.into(),
                stderr: String::new(),
            },
            _ => RexOutput {
                ok: true,
                stdout: String::new(),
                stderr: String::new(),
            },
        })
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    file_viewer::setup_rex::run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut ok_host,
        &mut out,
        &mut err,
    )
    .expect("install succeeds alongside unmanaged legacy file");
    assert_eq!(fs::read_to_string(&legacy).unwrap(), user_legacy);
    let init_now = fs::read_to_string(&config).unwrap();
    assert!(init_now.contains("require(\"herdr-file-viewer\")"));
    assert!(init_now.contains("require(\"file-viewer\")"));

    // 2. Uninstall removes file-viewer.lua & its require, still leaving user's herdr-file-viewer.lua intact.
    file_viewer::setup_rex::run_with(
        &SetupRexArgs {
            uninstall: true,
            ..Default::default()
        },
        &config,
        &bin,
        &mut ok_host,
        &mut out,
        &mut err,
    )
    .expect("uninstall succeeds");
    assert_eq!(fs::read_to_string(&legacy).unwrap(), user_legacy);
    assert_eq!(
        fs::read_to_string(&config).unwrap().trim(),
        "require(\"herdr-file-viewer\")"
    );

    // 3. Failed legacy-only uninstall rolls back herdr-file-viewer.lua and init.lua byte-for-byte
    //    and skips `config reload`; subsequent passing uninstall removes both cleanly.
    let legacy_only = "-- Managed by herdr-file-viewer setup rex.\n-- split-key: alt+f\n";
    let init_only = "local a = 1\nrequire(\"herdr-file-viewer\")\n";
    fs::write(&legacy, legacy_only).unwrap();
    fs::write(&config, init_only).unwrap();
    let mut reload_called = false;
    let mut fail_uninstall_host = |args: &[&str]| -> std::io::Result<RexOutput> {
        if args == ["config", "reload"] {
            reload_called = true;
        }
        Ok(match args {
            ["config", "check"] => RexOutput {
                ok: false,
                stdout: String::new(),
                stderr: "simulated uninstall check failure".into(),
            },
            _ => RexOutput {
                ok: true,
                stdout: String::new(),
                stderr: String::new(),
            },
        })
    };
    let err_res = file_viewer::setup_rex::run_with(
        &SetupRexArgs {
            uninstall: true,
            ..Default::default()
        },
        &config,
        &bin,
        &mut fail_uninstall_host,
        &mut out,
        &mut err,
    );
    assert!(err_res.is_err(), "failed legacy uninstall must error");
    assert!(!reload_called, "reload must be skipped on failed uninstall");
    assert_eq!(fs::read_to_string(&legacy).unwrap(), legacy_only);
    assert_eq!(fs::read_to_string(&config).unwrap(), init_only);

    file_viewer::setup_rex::run_with(
        &SetupRexArgs {
            uninstall: true,
            ..Default::default()
        },
        &config,
        &bin,
        &mut ok_host,
        &mut out,
        &mut err,
    )
    .expect("legacy-only uninstall succeeds");
    assert!(!legacy.exists(), "managed legacy module removed");
    assert_eq!(fs::read_to_string(&config).unwrap(), "local a = 1\n");
}

#[test]
fn setup_rex_migration_replaces_require_in_place_before_return_and_guards_concurrent_recreation() {
    let dir = TempDir::new();
    let rex_dir = dir.path().join("rex");
    let config = rex_dir.join("init.lua");
    let legacy = rex_dir.join("herdr-file-viewer.lua");
    let bin = dir.path().join("bin/file-viewer");
    fs::create_dir_all(&rex_dir).unwrap();

    // 1. An init.lua ending with `return` keeps `require("file-viewer")` BEFORE `return`!
    let legacy_body = "-- Managed by herdr-file-viewer setup rex.\n-- split-key: alt+f\n";
    let init_with_return = "local cfg = {}\nrequire(\"herdr-file-viewer\")\nreturn cfg\n";
    fs::write(&legacy, legacy_body).unwrap();
    fs::write(&config, init_with_return).unwrap();
    let mut ok_host = |args: &[&str]| -> std::io::Result<RexOutput> {
        Ok(match args {
            ["version"] => RexOutput {
                ok: true,
                stdout: "rex 1.0.1\napi: revision 31\n".into(),
                stderr: String::new(),
            },
            ["keymap", "--json"] => RexOutput {
                ok: true,
                stdout: r#"{"bindings":[]}"#.into(),
                stderr: String::new(),
            },
            ["config", "check"] => RexOutput {
                ok: true,
                stdout: r#"{"diagnostics":[]}"#.into(),
                stderr: String::new(),
            },
            _ => RexOutput {
                ok: true,
                stdout: String::new(),
                stderr: String::new(),
            },
        })
    };
    file_viewer::setup_rex::run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut ok_host,
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .expect("migration preserves require position before return");
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        "local cfg = {}\nrequire(\"file-viewer\")\nreturn cfg\n"
    );

    // 1b. Conditional `if/else` branches that each load the legacy module have BOTH branches
    //     migrated in place (neither branch is dropped).
    let _ = fs::remove_file(rex_dir.join("file-viewer.lua"));
    let init_with_branches = "if use_alt then\n  require(\"herdr-file-viewer\")\nelse\n  require(\"herdr-file-viewer\")\nend\n";
    fs::write(&legacy, legacy_body).unwrap();
    fs::write(&config, init_with_branches).unwrap();
    file_viewer::setup_rex::run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut ok_host,
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .expect("migration preserves require in every branch");
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        "if use_alt then\n  require(\"file-viewer\")\nelse\n  require(\"file-viewer\")\nend\n"
    );

    // 2. If the user concurrently recreates `herdr-file-viewer.lua` during `rex config check`
    //    and the check fails, rollback refuses to overwrite the newly saved file and preserves
    //    the stashed copy.
    let _ = fs::remove_file(rex_dir.join("file-viewer.lua"));
    fs::write(&legacy, legacy_body).unwrap();
    fs::write(&config, init_with_return).unwrap();
    let user_new_content = "-- concurrently saved by user editor\n";
    let legacy_for_hook = legacy.clone();
    let mut concurrent_host = |args: &[&str]| -> std::io::Result<RexOutput> {
        Ok(match args {
            ["version"] => RexOutput {
                ok: true,
                stdout: "rex 1.0.1\napi: revision 31\n".into(),
                stderr: String::new(),
            },
            ["keymap", "--json"] => RexOutput {
                ok: true,
                stdout: r#"{"bindings":[]}"#.into(),
                stderr: String::new(),
            },
            ["config", "check"] => {
                fs::write(&legacy_for_hook, user_new_content).unwrap();
                RexOutput {
                    ok: false,
                    stdout: String::new(),
                    stderr: "simulated check failure".into(),
                }
            }
            _ => RexOutput {
                ok: true,
                stdout: String::new(),
                stderr: String::new(),
            },
        })
    };
    let err = file_viewer::setup_rex::run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut concurrent_host,
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .expect_err("failed check must error");
    assert_eq!(
        fs::read_to_string(&legacy).unwrap(),
        user_new_content,
        "rollback must NOT overwrite a concurrently recreated legacy module"
    );
    assert!(
        err.to_string().contains("refusing to overwrite")
            && err.to_string().contains("preserved at"),
        "error must report the conflict and recovery path: {err}"
    );
}
