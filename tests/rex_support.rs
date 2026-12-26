//! Native Rex terminal integration tests:
//! - `setup rex` lifecycle (`--check`, install, idempotent rerun, key override preservation,
//!   conflict refusal, old Rex API refusal, `config check` rollback, `--uninstall`)
//! - `--print-root` canonical worktree resolution
//! - Controller `Z` host zoom & `W` worktree overlay through `RexCli`
//! - `root_picker::open_args_rex` & `open_viewer_rex`

mod common;

use common::{RecordingClipboard, TempDir, resolved};
use herdr_file_viewer::config::OpenDirection;
use herdr_file_viewer::controller::{
    Components, ContentProvider, Controller, EditorHandoff, EditorOutcome, GitService,
    RenderResult, RootProviders,
};
use herdr_file_viewer::git::{Baseline, Status};
use herdr_file_viewer::herdr::HerdrCli;
use herdr_file_viewer::intent::Intent;
use herdr_file_viewer::open_target::{CliAction, parse_args};
use herdr_file_viewer::rex::{DetectedHost, RexCli};
use herdr_file_viewer::root_picker::{
    Placement, Target, open_args_rex, open_viewer_for_host, open_viewer_rex,
};
use herdr_file_viewer::setup_rex::{RexOutput, SetupRexArgs, run_with};
use herdr_file_viewer::view_policy::ViewMode;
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
    let run_git = |cwd: &Path, args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&main_wt, &["init", "-q", "-b", "main"]);
    run_git(&main_wt, &["config", "user.email", "t@example.com"]);
    run_git(&main_wt, &["config", "user.name", "Test"]);
    fs::write(main_wt.join("a.txt"), "hello\n").unwrap();
    run_git(&main_wt, &["add", "-A"]);
    run_git(&main_wt, &["commit", "-q", "-m", "init"]);
    run_git(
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
    let exe = Path::new("/usr/local/bin/herdr-file-viewer");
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
            "HERDR_FILE_VIEWER_ROOT=/tmp/repo",
            "--env",
            "HERDR_FILE_VIEWER_OPEN=/tmp/repo/src/lib.rs",
            "--",
            "/usr/local/bin/herdr-file-viewer",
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
            "HERDR_FILE_VIEWER_ROOT=/tmp/repo",
            "--",
            "/usr/local/bin/herdr-file-viewer",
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
    let managed = dir.path().join("rex/herdr-file-viewer.lua");
    let bin = dir.path().join("bin/herdr-file-viewer");

    let calls: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let fail_check = Rc::new(RefCell::new(false));
    let timeout_check = Rc::new(RefCell::new(false));
    let user_bindings: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let api_rev = Rc::new(RefCell::new(31u64));

    let make_host = || {
        let calls = Rc::clone(&calls);
        let fail_check = Rc::clone(&fail_check);
        let timeout_check = Rc::clone(&timeout_check);
        let user_bindings = Rc::clone(&user_bindings);
        let api_rev = Rc::clone(&api_rev);
        let managed_ref = managed.clone();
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
                                    r#"{{"keys":["{k}"],"action":"{act}","source":"herdr-file-viewer.lua:1"}}"#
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
                    if *timeout_check.borrow() {
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "rex config check timed out",
                        ))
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

    // 3. Key conflict in user's init.lua refused cleanly (even with different modifier order).
    user_bindings
        .borrow_mut()
        .push(r#"{"keys":["alt+f"],"action":"pane.find","source":"init.lua:4"}"#.into());
    let err = run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut make_host(),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("alt+f is already bound"));
    assert!(err.to_string().contains("--split-key"));
    assert!(!managed.exists());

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

    // 5. Override conflicting key with `--split-key alt+v` succeeds, writes managed Lua + init.lua,
    // and reloads Rex.
    calls.borrow_mut().clear();
    let mut out = Vec::new();
    run_with(
        &SetupRexArgs {
            split_key: Some("alt+v".into()),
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
    assert!(summary.contains("alt+shift+f window"), "{summary}");
    assert_eq!(
        calls.borrow().as_slice(),
        &["version", "keymap --json", "config check", "config reload",],
        "normal setup must run config check then config reload"
    );
    let managed_v1 = fs::read_to_string(&managed).unwrap();
    // Verify all 4 bindings AND each individual `rex.action{ ... }` block body so swapping
    // placements or deleting an action body fails this test immediately.
    assert!(managed_v1.contains("rex.bind(\"alt+v\", \"file_viewer_split\")"));
    assert!(managed_v1.contains("rex.bind(\"alt+shift+f\", \"file_viewer_tab\")"));
    assert!(managed_v1.contains("rex.bind(\"alt+d\", \"file_viewer_at\")"));
    assert!(managed_v1.contains("rex.bind(\"alt+shift+d\", \"file_viewer_at_tab\")"));
    assert!(managed_v1.contains("if w.label == VIEWER_LABEL then"));
    assert!(managed_v1.contains("local neutral = home_dir()"));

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
    assert!(
        split_blk.contains("HERDR_FILE_VIEWER_ROOT = root"),
        "{split_blk}"
    );
    let tab_blk = action_block("file_viewer_tab");
    assert!(tab_blk.contains("find_viewer_for_root"), "{tab_blk}");
    assert!(tab_blk.contains("rex.session.new_window"), "{tab_blk}");
    assert!(
        tab_blk.contains("HERDR_FILE_VIEWER_ROOT = root"),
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

    // 7. Rerun with `--no-reload` preserves recorded `--split-key alt+v` and skips `config reload`.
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

    // 8. `config check` error rolls back both files byte-for-byte.
    let init_before = fs::read_to_string(&config).unwrap();
    *fail_check.borrow_mut() = true;
    let err = run_with(
        &SetupRexArgs {
            at_tab_key: Some("none".into()),
            ..Default::default()
        },
        &config,
        &bin,
        &mut make_host(),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("restored previous files"));
    assert_eq!(fs::read_to_string(&managed).unwrap(), managed_v1);
    assert_eq!(fs::read_to_string(&config).unwrap(), init_before);
    *fail_check.borrow_mut() = false;

    // 9. `--uninstall` rollback on `config check` timeout restores both files.
    *timeout_check.borrow_mut() = true;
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
    *timeout_check.borrow_mut() = false;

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
        !init_after_uninstall.contains("herdr-file-viewer"),
        "uninstall must remove our require line from init.lua: {init_after_uninstall:?}"
    );
    assert!(
        init_after_uninstall.contains("rex.bind(\"alt+t\", \"tsk\")"),
        "uninstall must preserve existing user lines in init.lua: {init_after_uninstall:?}"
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
fn setup_rex_refuses_non_utf8_init_or_managed_without_overwriting() {
    let dir = TempDir::new();
    let config = dir.path().join("rex/init.lua");
    let managed = dir.path().join("rex/herdr-file-viewer.lua");
    let bin = dir.path().join("bin/herdr-file-viewer");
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
        "unreadable non-UTF-8 herdr-file-viewer.lua must never be overwritten"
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

    // 1. Fresh install with `--no-reload` writes files, validates, and skips `config reload`.
    let out = Command::new(env!("CARGO_BIN_EXE_herdr-file-viewer"))
        .args(["setup", "rex", "--no-reload"])
        .env("REX_CONFIG", &config)
        .env("REX_BIN", &fake_rex)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "setup rex --no-reload failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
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
    let out = Command::new(env!("CARGO_BIN_EXE_herdr-file-viewer"))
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
    let out = Command::new(env!("CARGO_BIN_EXE_herdr-file-viewer"))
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
fn setup_rex_preserves_private_permissions_and_dotfiles_symlink() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = TempDir::new();
    let dotfiles_init = dir.path().join("dotfiles/rex-init.lua");
    let rex_dir = dir.path().join("config/rex");
    let config = rex_dir.join("init.lua");
    let bin = dir.path().join("bin/herdr-file-viewer");
    fs::create_dir_all(dotfiles_init.parent().unwrap()).unwrap();
    fs::create_dir_all(&rex_dir).unwrap();
    fs::write(&dotfiles_init, "-- private dotfiles init\n").unwrap();
    fs::set_permissions(&dotfiles_init, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&dotfiles_init, &config).unwrap();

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
    // Target file must have been updated AND retained 0600 permissions.
    let target_body = fs::read_to_string(&dotfiles_init).unwrap();
    assert!(target_body.contains("require(\"herdr-file-viewer\")"));
    assert_eq!(
        fs::metadata(&dotfiles_init).unwrap().permissions().mode() & 0o777,
        0o600,
        "init.lua must retain 0600 permissions"
    );
    // Backup must also be mode 0600.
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
}

#[test]
fn print_root_binary_flag_resolves_git_worktree_toplevel() {
    let dir = TempDir::new();
    let repo = dir.path().join("repo");
    let sub = repo.join("a/b/c");
    fs::create_dir_all(&sub).unwrap();
    let init = Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(init.success());

    let out = Command::new(env!("CARGO_BIN_EXE_herdr-file-viewer"))
        .args(["--print-root", sub.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    let got = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    assert_eq!(got, repo.canonicalize().unwrap());
}
