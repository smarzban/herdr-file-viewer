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
use herdr_file_viewer::intent::Intent;
use herdr_file_viewer::open_target::{CliAction, parse_args};
use herdr_file_viewer::rex::RexCli;
use herdr_file_viewer::root_picker::{Placement, Target, open_args_rex, open_viewer_rex};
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
fn host_zoom_in_rex_calls_rex_zoom_on_and_off() {
    let dir = TempDir::new();
    fs::write(dir.path().join("hello.rs"), "fn main() {}\n").unwrap();
    let (rex, calls) = RecordingRex::new();
    let mut ctrl =
        controller_with_rex(dir.path(), false, rex, Some("session:s1"), Some("block:b1"));

    ctrl.handle(Intent::OpenFullscreen);
    assert!(ctrl.view_state().zoomed, "Z zooms the active file");
    assert_eq!(
        *calls.lock().unwrap(),
        vec![vec!["zoom".to_string(), "--on".to_string()]]
    );

    // Pressing Z again releases host zoom cleanly.
    ctrl.handle(Intent::OpenFullscreen);
    assert!(!ctrl.view_state().zoomed, "second Z restores split");
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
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
    let (rex, _) = RecordingRex::with_replies(replies);
    let mut ctrl = controller_with_rex(
        &main_wt,
        true,
        rex,
        Some("session:s1"),
        Some("block:viewer"),
    );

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
}

// ---- Root picker Rex argv tests -----------------------------------------------------

#[test]
fn root_picker_rex_args_cover_split_tab_open_file_and_reject_flag_anchor() {
    let target = Target {
        root: PathBuf::from("/tmp/repo"),
        file: Some(PathBuf::from("/tmp/repo/src/lib.rs")),
    };
    let exe = Path::new("/usr/local/bin/herdr-file-viewer");

    let split = open_args_rex(
        &target,
        Placement::Split(OpenDirection::Down),
        exe,
        Some("block:abc"),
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
    )
    .unwrap();
    assert_eq!(
        tab,
        vec![
            "run",
            "--shell=none",
            "--label",
            "Files",
            "--env",
            "HERDR_FILE_VIEWER_ROOT=/tmp/repo",
            "--",
            "/usr/local/bin/herdr-file-viewer",
        ]
    );

    let (rex, calls) = RecordingRex::with_replies(HashMap::from([(tab.join(" "), String::new())]));
    open_viewer_rex(
        &rex,
        &Target {
            root: PathBuf::from("/tmp/repo"),
            file: None,
        },
        Placement::Tab,
        exe,
        None,
    )
    .unwrap();
    assert_eq!(calls.lock().unwrap().len(), 1);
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
        CliAction::PrintRoot(PathBuf::from("/tmp/some-dir"))
    );
    assert_eq!(
        parse_args(["--print-root=/tmp/other"]),
        CliAction::PrintRoot(PathBuf::from("/tmp/other"))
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
    let user_bindings: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let api_rev = Rc::new(RefCell::new(31u64));

    let make_host = || {
        let calls = Rc::clone(&calls);
        let fail_check = Rc::clone(&fail_check);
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
                    if *fail_check.borrow() {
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

    // 2. Old Rex API revision refused cleanly with no files written.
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
    assert!(!config.exists());
    *api_rev.borrow_mut() = 31;

    // 3. Key conflict in user's init.lua refused cleanly with no files written.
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
    assert!(!config.exists());

    // 4. Override conflicting key with `--split-key alt+v` succeeds, writes managed Lua + init.lua, reloads.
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
    let managed_v1 = fs::read_to_string(&managed).unwrap();
    assert!(managed_v1.contains("rex.bind(\"alt+v\", \"file_viewer_split\")"));
    assert!(managed_v1.contains("rex.bind(\"alt+shift+f\", \"file_viewer_tab\")"));
    assert!(managed_v1.contains("rex.bind(\"alt+d\", \"file_viewer_at\")"));
    assert!(managed_v1.contains("rex.bind(\"alt+shift+d\", \"file_viewer_at_tab\")"));

    // 5. `--check` now reports bound.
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

    // 6. Rerun without key flags preserves recorded `--split-key alt+v` idempotently.
    run_with(
        &SetupRexArgs::default(),
        &config,
        &bin,
        &mut make_host(),
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(fs::read_to_string(&managed).unwrap(), managed_v1);

    // 7. `config check` failure rolls back both files byte-for-byte.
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

    // 8. `--uninstall` removes managed module and require line, reloads, and `--check` is unbound.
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
