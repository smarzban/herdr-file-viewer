//! `file-viewer setup rex`: installs managed Rex terminal actions and keybindings.
//!
//! Owns one Lua module (`file-viewer.lua`) beside Rex's `init.lua` and adds one
//! `require("file-viewer")` line to the end of `init.lua`. Automatically migrates an older
//! managed `herdr-file-viewer.lua` + `require("herdr-file-viewer")` install in place (carrying
//! over any custom keybindings). Every validation (Rex API revision, key notation, keymap
//! conflicts) completes before any file is written; after writing, `rex --autostart=false config
//! check` verifies the merged config and restores every modified file byte-for-byte if Rex rejects
//! it, then calls `rex --autostart=false config reload`.

use serde::Deserialize;
use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SPLIT_ACTION: &str = "file_viewer_split";
pub const TAB_ACTION: &str = "file_viewer_tab";
pub const AT_ACTION: &str = "file_viewer_at";
pub const AT_TAB_ACTION: &str = "file_viewer_at_tab";

pub const DEFAULT_SPLIT_KEY: &str = "alt+f";
pub const DEFAULT_TAB_KEY: &str = "alt+shift+f";
pub const DEFAULT_AT_KEY: &str = "alt+d";
pub const DEFAULT_AT_TAB_KEY: &str = "alt+shift+d";

/// Minimum Rex server API revision (`rex version`) required by the managed Lua actions
/// (`rex.action`, `rex.session.new_split`, `rex.session.new_window`, `rex.session.new_layer`,
/// and `com.superlogical.terminal` block calls).
pub const MIN_REX_API_REVISION: u64 = 10;

const MANAGED_FILE: &str = "file-viewer.lua";
const MODULE_NAME: &str = "file-viewer";
const MARKER: &str = "-- Managed by file-viewer setup rex.";
const REQUIRE_LINE: &str =
    "require(\"file-viewer\") -- file-viewer setup rex: file viewer actions and keys";

const LEGACY_MANAGED_FILE: &str = "herdr-file-viewer.lua";
const LEGACY_MODULE_NAME: &str = "herdr-file-viewer";
const LEGACY_MARKER: &str = "-- Managed by herdr-file-viewer setup rex.";

const SPLIT_KEY_HEADER: &str = "-- split-key: ";
const TAB_KEY_HEADER: &str = "-- tab-key: ";
const AT_KEY_HEADER: &str = "-- at-key: ";
const AT_TAB_KEY_HEADER: &str = "-- at-tab-key: ";
const NONE: &str = "none";

const SETUP_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Parsed CLI options for `file-viewer setup rex`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SetupRexArgs {
    pub check: bool,
    pub uninstall: bool,
    pub no_reload: bool,
    pub split_key: Option<String>,
    pub tab_key: Option<String>,
    pub at_key: Option<String>,
    pub at_tab_key: Option<String>,
    pub usage_error: Option<String>,
}

/// Output from one `rex --autostart=false <args…>` invocation.
#[derive(Debug, Clone)]
pub struct RexOutput {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KeySet {
    split: Option<String>,
    tab: Option<String>,
    at: Option<String>,
    at_tab: Option<String>,
}

impl KeySet {
    fn iter(&self) -> [(&'static str, &'static str, &'static str, Option<&str>); 4] {
        [
            ("--split-key", "split", SPLIT_ACTION, self.split.as_deref()),
            ("--tab-key", "window", TAB_ACTION, self.tab.as_deref()),
            ("--at-key", "open at", AT_ACTION, self.at.as_deref()),
            (
                "--at-tab-key",
                "open at (window)",
                AT_TAB_ACTION,
                self.at_tab.as_deref(),
            ),
        ]
    }
}

/// Entry point invoked from `main.rs` for `file-viewer setup rex …`.
pub fn run(args: SetupRexArgs) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let config_path = resolve_rex_config_path()?;
    let binary = invoked_binary_path()?;
    let result = run_with(
        &args,
        &config_path,
        &binary,
        &mut live_rex_call,
        &mut stdout,
        &mut stderr,
    );
    match result {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = writeln!(stderr, "error: {e}");
            std::process::exit(1);
        }
    }
}

/// Testable core for `setup rex`. Runs without touching the real environment when given an
/// explicit `config_path`, `binary`, and `host` closure.
pub fn run_with(
    args: &SetupRexArgs,
    config_path: &Path,
    binary: &Path,
    host: &mut impl FnMut(&[&str]) -> io::Result<RexOutput>,
    stdout: &mut impl Write,
    _stderr: &mut impl Write,
) -> io::Result<()> {
    if let Some(msg) = &args.usage_error {
        return Err(err(msg));
    }

    let managed_path = managed_path_for(config_path);
    let legacy_path = legacy_managed_path_for(config_path);

    if args.check {
        let init = fs::read_to_string(config_path).unwrap_or_default();
        let init_body = strip_bom(&init);
        let managed = fs::read_to_string(&managed_path).unwrap_or_default();
        let current_bound = requires_module(init_body) && is_managed(strip_bom(&managed));
        let legacy_bound = !current_bound
            && requires_named_module(init_body, LEGACY_MODULE_NAME)
            && fs::read_to_string(&legacy_path)
                .map(|t| is_legacy_managed(strip_bom(&t)))
                .unwrap_or(false);
        writeln!(
            stdout,
            "{}",
            if current_bound || legacy_bound {
                "bound"
            } else {
                "unbound"
            }
        )?;
        return Ok(());
    }

    if args.uninstall {
        return uninstall_with(args, config_path, &managed_path, &legacy_path, host, stdout);
    }

    // 1. Check Rex CLI & API revision before touching any files.
    let version_out = rex_ok(host, &["version"])?;
    require_min_rex(&version_out)?;

    // 2. Resolve effective keybindings: explicit flag > existing managed header > legacy managed
    // header > default. An unmanaged `herdr-file-viewer.lua` (not created by our older installer)
    // is left strictly untouched.
    let existing_managed = read_optional_file(&managed_path)?;
    if let Some(ref text) = existing_managed
        && !is_managed(strip_bom(text))
    {
        return Err(err(format!(
            "{} exists but is not managed by `file-viewer setup rex`; move or remove it first",
            managed_path.display()
        )));
    }
    let (migrating_legacy, legacy_unmanaged) = match read_optional_file(&legacy_path) {
        Ok(Some(text)) if is_legacy_managed(strip_bom(&text)) => (Some(text), false),
        Ok(Some(_)) | Err(_) => (None, true),
        Ok(None) => (None, false),
    };
    let recorded = existing_managed
        .as_deref()
        .or(migrating_legacy.as_deref())
        .map(|t| recorded_keys(strip_bom(t)));

    let resolve_one = |flag_val: &Option<String>,
                       flag_name: &str,
                       rec: Option<&Option<String>>,
                       default_key: &str|
     -> io::Result<Option<String>> {
        match flag_val {
            Some(raw) => parse_key(raw, flag_name),
            None => match rec {
                Some(prev) => Ok(prev.clone()),
                None => parse_key(default_key, flag_name),
            },
        }
    };

    let keys = KeySet {
        split: resolve_one(
            &args.split_key,
            "--split-key",
            recorded.as_ref().map(|r| &r.split),
            DEFAULT_SPLIT_KEY,
        )?,
        tab: resolve_one(
            &args.tab_key,
            "--tab-key",
            recorded.as_ref().map(|r| &r.tab),
            DEFAULT_TAB_KEY,
        )?,
        at: resolve_one(
            &args.at_key,
            "--at-key",
            recorded.as_ref().map(|r| &r.at),
            DEFAULT_AT_KEY,
        )?,
        at_tab: resolve_one(
            &args.at_tab_key,
            "--at-tab-key",
            recorded.as_ref().map(|r| &r.at_tab),
            DEFAULT_AT_TAB_KEY,
        )?,
    };

    // Reject duplicate keys among our own four actions.
    let mut seen_ours: HashSet<&str> = HashSet::new();
    for (flag, _, _, key) in keys.iter() {
        if let Some(k) = key
            && !seen_ours.insert(k)
        {
            return Err(err(format!(
                "duplicate key `{k}` assigned via {flag}; give each action a distinct key or `none`"
            )));
        }
    }

    // 3. Query current Rex keymap and reject conflicts with user bindings.
    let keymap_json = rex_ok(host, &["keymap", "--json"])?;
    check_keymap_conflicts(
        &keymap_json,
        &keys,
        &managed_path,
        existing_managed.is_some(),
        &legacy_path,
        migrating_legacy.is_some(),
    )?;

    // 4. Prepare new managed file + updated init.lua. When migrating a legacy `herdr-file-viewer`
    // require (and no user-owned `herdr-file-viewer.lua` exists), replace the legacy call in place
    // so an `init.lua` ending in `return` or loading conditionally stays valid Lua.
    let new_managed = render_lua(binary, &keys)?;
    let existing_init = read_optional_file(config_path)?;
    let new_init = match &existing_init {
        Some(text) if legacy_unmanaged => {
            if requires_module(strip_bom(text)) {
                text.clone()
            } else {
                append_require(text)
            }
        }
        Some(text) => migrate_legacy_require_in_place(text),
        None => format!("{REQUIRE_LINE}\n"),
    };

    let managed_changed = existing_managed.as_deref() != Some(new_managed.as_str());
    let init_changed = existing_init.as_deref() != Some(new_init.as_str());

    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let backup = if init_changed && let Some(ref old_init) = existing_init {
        Some(write_backup_for(config_path, old_init)?)
    } else {
        None
    };

    // 5. Stage any legacy managed file for removal, write files, validate with `rex config check`,
    // and roll back ONLY files this invocation changed (never overwriting concurrent user edits,
    // and reporting any rollback error + backup path explicitly).
    let stashed_legacy = if migrating_legacy.is_some() {
        Some(stash_for_uninstall(&legacy_path)?)
    } else {
        None
    };
    if managed_changed && let Err(e) = write_atomic(&managed_path, &new_managed) {
        let mut rollback_errs = Vec::new();
        if let Some(ref stashed) = stashed_legacy
            && let Err(re) = restore_stashed(stashed, &legacy_path)
        {
            rollback_errs.push(format!("{}: {re}", legacy_path.display()));
        }
        return Err(err(format_rollback_error(
            &format!("could not write {}: {e}", managed_path.display()),
            &rollback_errs,
            backup.as_deref(),
        )));
    }
    if init_changed && let Err(e) = write_atomic(config_path, &new_init) {
        let mut rollback_errs = Vec::new();
        if managed_changed
            && let Err(re) = restore_file(
                &managed_path,
                Some(&new_managed),
                existing_managed.as_deref(),
            )
        {
            rollback_errs.push(format!("{}: {re}", managed_path.display()));
        }
        if let Some(ref stashed) = stashed_legacy
            && let Err(re) = restore_stashed(stashed, &legacy_path)
        {
            rollback_errs.push(format!("{}: {re}", legacy_path.display()));
        }
        return Err(err(format_rollback_error(
            &format!("could not update {}: {e}", config_path.display()),
            &rollback_errs,
            backup.as_deref(),
        )));
    }

    let check_failure = match host(&["config", "check"]) {
        Ok(check) if check.ok && !config_check_has_errors(&check.stdout) => None,
        Ok(check) => Some(format!(
            "rex config check failed after updating {}:\n{}",
            config_path.display(),
            combined_output(&check)
        )),
        Err(e) => Some(format!(
            "rex config check failed to run after updating {}: {e}",
            config_path.display()
        )),
    };
    if let Some(reason) = check_failure {
        let mut rollback_errs = Vec::new();
        if managed_changed
            && let Err(re) = restore_file(
                &managed_path,
                Some(&new_managed),
                existing_managed.as_deref(),
            )
        {
            rollback_errs.push(format!("{}: {re}", managed_path.display()));
        }
        if init_changed
            && let Err(re) = restore_file(config_path, Some(&new_init), existing_init.as_deref())
        {
            rollback_errs.push(format!("{}: {re}", config_path.display()));
        }
        if let Some(ref stashed) = stashed_legacy
            && let Err(re) = restore_stashed(stashed, &legacy_path)
        {
            rollback_errs.push(format!("{}: {re}", legacy_path.display()));
        }
        return Err(err(format_rollback_error(
            &reason,
            &rollback_errs,
            backup.as_deref(),
        )));
    }

    if let Some(stashed) = stashed_legacy
        && let Err(e) = fs::remove_file(&stashed)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(err(format!(
            "migrated Rex config, but could not delete staged legacy module {}: {e}",
            stashed.display()
        )));
    }

    // 6. Reload Rex config unless `--no-reload`.
    let reloaded = if args.no_reload {
        false
    } else {
        let r = host(&["config", "reload"])?;
        if !r.ok {
            return Err(err(format!(
                "config was written and validated, but `rex config reload` failed:\n{}",
                combined_output(&r)
            )));
        }
        true
    };

    // 7. Print concise summary.
    writeln!(stdout, "Rex config:     {}", config_path.display())?;
    writeln!(stdout, "Managed module: {}", managed_path.display())?;
    if migrating_legacy.is_some() {
        writeln!(stdout, "Migrated from:  {}", legacy_path.display())?;
    }
    writeln!(stdout, "Binary:         {}", binary.display())?;
    if let Some(bp) = backup {
        writeln!(stdout, "Backup:         {}", bp.display())?;
    }
    let shortcuts: Vec<String> = keys
        .iter()
        .into_iter()
        .filter_map(|(_, label, _, k)| k.map(|k| format!("{k} {label}")))
        .collect();
    if shortcuts.is_empty() {
        writeln!(
            stdout,
            "Shortcuts:      none (actions available in Rex command palette)"
        )?;
    } else {
        writeln!(stdout, "Shortcuts:      {}", shortcuts.join(", "))?;
    }
    writeln!(
        stdout,
        "Reloaded:       {}",
        if reloaded {
            "yes"
        } else {
            "skipped (--no-reload)"
        }
    )?;
    Ok(())
}

fn uninstall_with(
    args: &SetupRexArgs,
    config_path: &Path,
    managed_path: &Path,
    legacy_path: &Path,
    host: &mut impl FnMut(&[&str]) -> io::Result<RexOutput>,
    stdout: &mut impl Write,
) -> io::Result<()> {
    let existing_managed = read_optional_file(managed_path)?;
    if let Some(ref text) = existing_managed
        && !is_managed(strip_bom(text))
    {
        return Err(err(format!(
            "{} is not managed by `file-viewer setup rex`; refusing to remove it",
            managed_path.display()
        )));
    }
    let (existing_legacy, legacy_unmanaged) = match read_optional_file(legacy_path) {
        Ok(Some(text)) if is_legacy_managed(strip_bom(&text)) => (Some(text), false),
        Ok(Some(_)) | Err(_) => (None, true),
        Ok(None) => (None, false),
    };
    let existing_init = read_optional_file(config_path)?;
    let new_init = existing_init.as_deref().map(|text| {
        let stripped = remove_require_lines(text);
        if legacy_unmanaged {
            stripped
        } else {
            remove_require_lines_for(&stripped, LEGACY_MODULE_NAME)
        }
    });
    let init_changed = existing_init.as_deref() != new_init.as_deref();

    if existing_managed.is_none() && existing_legacy.is_none() && !init_changed {
        writeln!(stdout, "file-viewer is not configured in Rex.")?;
        return Ok(());
    }

    let backup = if init_changed && let Some(ref old_init) = existing_init {
        Some(write_backup_for(config_path, old_init)?)
    } else {
        None
    };

    // Move the managed entries aside by rename rather than unlinking upfront so that rolling back
    // a failed uninstall restores the exact directory entry (including symlinks).
    let stashed_managed = if existing_managed.is_some() {
        Some(stash_for_uninstall(managed_path)?)
    } else {
        None
    };
    let stashed_legacy = if existing_legacy.is_some() {
        match stash_for_uninstall(legacy_path) {
            Ok(p) => Some(p),
            Err(e) => {
                let mut rollback_errs = Vec::new();
                if let Some(ref stashed) = stashed_managed
                    && let Err(re) = restore_stashed(stashed, managed_path)
                {
                    rollback_errs.push(format!("{}: {re}", managed_path.display()));
                }
                return Err(err(format_rollback_error(
                    &format!("could not stage {}: {e}", legacy_path.display()),
                    &rollback_errs,
                    backup.as_deref(),
                )));
            }
        }
    } else {
        None
    };

    if init_changed
        && let Some(ref content) = new_init
        && let Err(e) = write_atomic(config_path, content)
    {
        let mut rollback_errs = Vec::new();
        if let Some(ref stashed) = stashed_managed
            && let Err(re) = restore_stashed(stashed, managed_path)
        {
            rollback_errs.push(format!("{}: {re}", managed_path.display()));
        }
        if let Some(ref stashed) = stashed_legacy
            && let Err(re) = restore_stashed(stashed, legacy_path)
        {
            rollback_errs.push(format!("{}: {re}", legacy_path.display()));
        }
        return Err(err(format_rollback_error(
            &format!("could not update {}: {e}", config_path.display()),
            &rollback_errs,
            backup.as_deref(),
        )));
    }

    let check_failure = match host(&["config", "check"]) {
        Ok(check) if check.ok && !config_check_has_errors(&check.stdout) => None,
        Ok(check) => Some(format!(
            "rex config check failed after uninstalling:\n{}",
            combined_output(&check)
        )),
        Err(e) => Some(format!(
            "rex config check failed to run after uninstalling: {e}"
        )),
    };
    if let Some(reason) = check_failure {
        let mut rollback_errs = Vec::new();
        if let Some(ref stashed) = stashed_managed
            && let Err(re) = restore_stashed(stashed, managed_path)
        {
            rollback_errs.push(format!("{}: {re}", managed_path.display()));
        }
        if let Some(ref stashed) = stashed_legacy
            && let Err(re) = restore_stashed(stashed, legacy_path)
        {
            rollback_errs.push(format!("{}: {re}", legacy_path.display()));
        }
        if init_changed
            && let Err(re) =
                restore_file(config_path, new_init.as_deref(), existing_init.as_deref())
        {
            rollback_errs.push(format!("{}: {re}", config_path.display()));
        }
        return Err(err(format_rollback_error(
            &reason,
            &rollback_errs,
            backup.as_deref(),
        )));
    }

    for stashed in [stashed_managed, stashed_legacy].into_iter().flatten() {
        if let Err(e) = fs::remove_file(&stashed)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(err(format!(
                "uninstalled Rex config, but could not delete staged module {}: {e}",
                stashed.display()
            )));
        }
    }

    if !args.no_reload {
        let r = host(&["config", "reload"])?;
        if !r.ok {
            return Err(err(format!(
                "uninstalled, but `rex config reload` failed:\n{}",
                combined_output(&r)
            )));
        }
    }

    writeln!(
        stdout,
        "Removed Rex integration from {}",
        config_path.display()
    )?;
    if let Some(bp) = backup {
        writeln!(stdout, "Backup: {}", bp.display())?;
    }
    Ok(())
}

/// Resolve Rex's `init.lua` path: `$REX_CONFIG`, else `$XDG_CONFIG_HOME/rex/init.lua` or
/// `~/.config/rex/init.lua` on Unix, or `%APPDATA%\rex\init.lua` on Windows.
pub fn resolve_rex_config_path() -> io::Result<PathBuf> {
    resolve_rex_config_path_with(cfg!(windows), |k| env::var_os(k))
}

fn resolve_rex_config_path_with(
    windows: bool,
    var_os: impl Fn(&str) -> Option<OsString>,
) -> io::Result<PathBuf> {
    let var = |name: &str| var_os(name).filter(|v| !v.is_empty());
    if let Some(p) = var("REX_CONFIG") {
        let pb = PathBuf::from(p);
        return if pb.is_absolute() {
            Ok(pb)
        } else {
            Ok(env::current_dir()?.join(pb))
        };
    }
    let root = if windows {
        var("APPDATA")
            .map(PathBuf::from)
            .or_else(|| {
                var("USERPROFILE").map(|p| PathBuf::from(p).join("AppData").join("Roaming"))
            })
            .ok_or_else(|| err("APPDATA or USERPROFILE is required to locate the Rex config"))?
    } else {
        var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".config")))
            .ok_or_else(|| err("HOME or XDG_CONFIG_HOME is required to locate the Rex config"))?
    };
    Ok(root.join("rex").join("init.lua"))
}

fn managed_path_for(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(MANAGED_FILE)
}

fn legacy_managed_path_for(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(LEGACY_MANAGED_FILE)
}

/// Prefer the invoked symlink path (e.g. `~/.local/bin/file-viewer`) when argv[0] resolves
/// to a file so upgrades in place don't break the Lua path; otherwise fall back to `current_exe()`.
fn invoked_binary_path() -> io::Result<PathBuf> {
    if let Some(arg0) = env::args_os().next().filter(|s| !s.is_empty()) {
        let p = PathBuf::from(&arg0);
        if p.is_absolute() && p.is_file() {
            return Ok(p);
        }
        if p.components().count() > 1 {
            let joined = env::current_dir()?.join(&p);
            if joined.is_file() {
                return Ok(joined);
            }
        } else if let Some(path_var) = env::var_os("PATH") {
            for dir in env::split_paths(&path_var) {
                let cand = dir.join(&p);
                if cand.is_file() {
                    return if cand.is_absolute() {
                        Ok(cand)
                    } else {
                        Ok(env::current_dir()?.join(cand))
                    };
                }
            }
        }
    }
    env::current_exe()
}

fn live_rex_call(args: &[&str]) -> io::Result<RexOutput> {
    let program = crate::rex::resolve_program_from_env();
    live_rex_call_with(&program, args, SETUP_CALL_TIMEOUT)
}

fn live_rex_call_with(
    program: &OsString,
    args: &[&str],
    timeout: Duration,
) -> io::Result<RexOutput> {
    let mut cmd = Command::new(program);
    cmd.arg("--autostart=false")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::proc::in_launch_dir(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| {
        err(format!(
            "could not start `rex` ({}): {e}. Install Rex and ensure `rex` is on PATH (or set REX_BIN)",
            program.to_string_lossy()
        ))
    })?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    if let Some(mut out) = stdout_pipe {
        let _ = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = io::Read::read_to_end(&mut out, &mut buf);
            let _ = out_tx.send(buf);
        });
    } else {
        let _ = out_tx.send(Vec::new());
    }
    if let Some(mut err_p) = stderr_pipe {
        let _ = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = io::Read::read_to_end(&mut err_p, &mut buf);
            let _ = err_tx.send(buf);
        });
    } else {
        let _ = err_tx.send(Vec::new());
    }
    let deadline = Instant::now() + timeout;
    let status = match crate::proc::wait_until(&mut child, deadline) {
        Some(s) => s,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "rex {} timed out after {}s",
                    args.join(" "),
                    timeout.as_secs()
                ),
            ));
        }
    };
    let stdout = String::from_utf8_lossy(
        &out_rx
            .recv_timeout(Duration::from_millis(200))
            .unwrap_or_default(),
    )
    .into_owned();
    let stderr = String::from_utf8_lossy(
        &err_rx
            .recv_timeout(Duration::from_millis(200))
            .unwrap_or_default(),
    )
    .into_owned();
    Ok(RexOutput {
        ok: status.success(),
        stdout,
        stderr,
    })
}

fn rex_ok(
    host: &mut impl FnMut(&[&str]) -> io::Result<RexOutput>,
    args: &[&str],
) -> io::Result<String> {
    let output = host(args)?;
    if !output.ok {
        return Err(err(format!(
            "rex {} failed: {}",
            args.join(" "),
            combined_output(&output)
        )));
    }
    Ok(output.stdout)
}

fn combined_output(output: &RexOutput) -> String {
    let mut parts = Vec::new();
    let out = output.stdout.trim();
    let err_s = output.stderr.trim();
    if !out.is_empty() {
        parts.push(out);
    }
    if !err_s.is_empty() {
        parts.push(err_s);
    }
    parts.join("\n")
}

/// Parse `api: revision N` from `rex version` and require `>= MIN_REX_API_REVISION`.
pub fn require_min_rex(version_output: &str) -> io::Result<()> {
    let revision = version_output
        .lines()
        .find_map(|line| line.trim().strip_prefix("api: revision "))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok())
        .ok_or_else(|| {
            err(format!(
                "could not read the Rex API revision from `rex version` ({})",
                version_output.trim()
            ))
        })?;
    if revision < MIN_REX_API_REVISION {
        return Err(err(format!(
            "Rex API revision {revision} found; file-viewer needs revision {MIN_REX_API_REVISION} or newer. Update Rex, then rerun `file-viewer setup rex`"
        )));
    }
    Ok(())
}

/// Canonicalize one Rex key chord so both modifier order (`shift+alt+f` vs `alt+shift+f`) and
/// modifier aliases (`option+f` / `opt+f` vs `alt+f`, `control` vs `ctrl`, `cmd`/`meta`/`win` vs
/// `super`) compare identically across duplicate and keymap conflict checks.
fn canonicalize_chord(chord: &str) -> Option<String> {
    let lower = chord.to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let parts: Vec<&str> = lower.split('+').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    if parts.len() == 1 {
        return Some(lower);
    }
    let (mods, base) = parts.split_at(parts.len() - 1);
    fn canonical_mod(m: &str) -> &str {
        match m {
            "ctrl" | "control" => "ctrl",
            "alt" | "opt" | "option" => "alt",
            "shift" => "shift",
            "super" | "cmd" | "command" | "meta" | "win" => "super",
            other => other,
        }
    }
    let rank = |m: &str| match m {
        "ctrl" => 0,
        "alt" => 1,
        "shift" => 2,
        "super" => 3,
        _ => 4,
    };
    let mut mods: Vec<&str> = mods.iter().map(|m| canonical_mod(m)).collect();
    mods.sort_by(|a, b| rank(a).cmp(&rank(b)).then(a.cmp(b)));
    mods.push(base[0]);
    Some(mods.join("+"))
}

/// Validate a key in Rex notation (`alt+f`, `alt+shift+f`, `ctrl+b>f`) or `none`.
pub fn parse_key(raw: &str, flag: &str) -> io::Result<Option<String>> {
    let key = raw.trim();
    if key.eq_ignore_ascii_case(NONE) {
        return Ok(None);
    }
    let bad = key.is_empty()
        || key
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '\\'));
    if bad {
        return Err(err(format!(
            "{flag} {raw:?}: expected a Rex key such as alt+f, alt+shift+f, or none"
        )));
    }
    let chords: Option<Vec<String>> = key.split('>').map(canonicalize_chord).collect();
    let Some(chords) = chords else {
        return Err(err(format!(
            "{flag} {raw:?}: expected a Rex key such as alt+f, alt+shift+f, or none"
        )));
    };
    Ok(Some(chords.join(">")))
}

#[derive(Deserialize, Default)]
struct KeymapOutput {
    #[serde(default)]
    bindings: Vec<KeymapBinding>,
}

#[derive(Deserialize)]
struct KeymapBinding {
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    action: String,
    #[serde(default)]
    source: Option<String>,
}

fn check_keymap_conflicts(
    keymap_json: &str,
    keys: &KeySet,
    managed_path: &Path,
    has_existing_managed: bool,
    legacy_path: &Path,
    has_existing_legacy: bool,
) -> io::Result<()> {
    let parsed: KeymapOutput = serde_json::from_str(keymap_json)
        .map_err(|e| err(format!("could not parse `rex keymap --json`: {e}")))?;

    for (flag, _, _, requested) in keys.iter() {
        let Some(want) = requested else { continue };
        for b in &parsed.bindings {
            let source = b.source.as_deref().unwrap_or("");
            if (has_existing_managed && is_source_file(source, managed_path, MANAGED_FILE))
                || (has_existing_legacy && is_source_file(source, legacy_path, LEGACY_MANAGED_FILE))
            {
                continue;
            }
            let bound = b
                .keys
                .iter()
                .map(|c| canonicalize_chord(c).unwrap_or_else(|| c.to_ascii_lowercase()))
                .collect::<Vec<_>>()
                .join(">");
            if bound == want {
                let loc = if source.is_empty() {
                    String::new()
                } else {
                    format!(" ({source})")
                };
                return Err(err(format!(
                    "{want} is already bound in the Rex config: {bound} -> {}{loc}. Pass `{flag} <other-key>` or `{flag} none` to choose another shortcut",
                    b.action
                )));
            }
        }
    }
    Ok(())
}

/// Normalize a path string across `/` and `\` for cross-platform source comparison.
fn normalize_source_path(s: &str) -> String {
    s.replace('\\', "/")
}

/// Whether a Rex keymap `source` string (e.g. `/Users/u/.config/rex/file-viewer.lua:187`
/// or `C:\Users\u\AppData\Roaming\rex\file-viewer.lua:187:1`) refers to our managed file
/// at `managed_path` (never an unrelated `file-viewer.lua` in another directory).
#[cfg(test)]
fn is_our_source(source: &str, managed_path: &Path) -> bool {
    is_source_file(source, managed_path, MANAGED_FILE)
}

fn is_source_file(source: &str, managed_path: &Path, bare_file_name: &str) -> bool {
    // Strip up to two trailing `:<digits>` (`:line` or `:line:col`) suffixes from the right so
    // Windows drive colons (`C:\...`) are never split.
    let mut path_part = source.trim();
    for _ in 0..2 {
        if let Some((head, tail)) = path_part.rsplit_once(':')
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit())
        {
            path_part = head;
        } else {
            break;
        }
    }
    if path_part.is_empty() {
        return false;
    }
    // Relative bare filename reported by Rex inside its own config dir (no path separator).
    if !path_part.contains('/') && !path_part.contains('\\') {
        return path_part == bare_file_name;
    }
    // Canonicalize both when present on disk (handles symlinks / `/tmp` vs `/private/tmp`).
    if let (Ok(a), Ok(b)) = (fs::canonicalize(path_part), fs::canonicalize(managed_path)) {
        return a == b;
    }
    let norm_src = normalize_source_path(path_part);
    let norm_managed = normalize_source_path(&managed_path.to_string_lossy());
    if cfg!(windows) {
        norm_src.eq_ignore_ascii_case(&norm_managed)
    } else {
        norm_src == norm_managed
    }
}

#[derive(Deserialize, Default)]
struct ConfigCheckOutput {
    #[serde(default)]
    diagnostics: Vec<ConfigDiagnostic>,
}

#[derive(Deserialize)]
struct ConfigDiagnostic {
    #[serde(default)]
    severity: Option<String>,
}

fn config_check_has_errors(stdout: &str) -> bool {
    serde_json::from_str::<ConfigCheckOutput>(stdout)
        .map(|out| {
            out.diagnostics.iter().any(|d| {
                d.severity
                    .as_deref()
                    .is_none_or(|s| s.eq_ignore_ascii_case("error"))
            })
        })
        .unwrap_or(false)
}

fn recorded_keys(managed: &str) -> KeySet {
    let find = |prefix: &str| {
        managed
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .map(str::trim)
            .filter(|k| !k.is_empty() && !k.eq_ignore_ascii_case(NONE))
            .map(|k| {
                k.split('>')
                    .map(|c| canonicalize_chord(c).unwrap_or_else(|| c.to_ascii_lowercase()))
                    .collect::<Vec<_>>()
                    .join(">")
            })
    };
    KeySet {
        split: find(SPLIT_KEY_HEADER),
        tab: find(TAB_KEY_HEADER),
        at: find(AT_KEY_HEADER),
        at_tab: find(AT_TAB_KEY_HEADER),
    }
}

fn is_managed(text: &str) -> bool {
    text.starts_with(MARKER) || text.starts_with(LEGACY_MARKER)
}

fn is_legacy_managed(text: &str) -> bool {
    text.starts_with(LEGACY_MARKER)
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// Whether an uncommented, statement-level `require("file-viewer")` call is already present
/// in `init.lua`. Uses the exact same scanner as [`remove_require_lines`] so `--check`, install,
/// and `--uninstall` never disagree.
pub fn requires_module(init: &str) -> bool {
    requires_named_module(init, MODULE_NAME)
}

fn requires_named_module(init: &str, module_name: &str) -> bool {
    !find_module_require_spans_for(strip_bom(init), module_name).is_empty()
}

/// Migrate `init.lua` to load `file-viewer`: if `require("file-viewer")` is already present,
/// only strip any leftover `require("herdr-file-viewer")` calls; otherwise, if a statement-level
/// `require("herdr-file-viewer")` exists, replace its first occurrence IN PLACE (preserving
/// position before any trailing `return` or conditional block) and strip any duplicates; else
/// append `REQUIRE_LINE` at the end.
fn migrate_legacy_require_in_place(init: &str) -> String {
    if requires_module(strip_bom(init)) {
        return remove_require_lines_for(init, LEGACY_MODULE_NAME);
    }
    let bom_len = if init.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let body = &init[bom_len..];
    let spans = find_module_require_spans_for(body, LEGACY_MODULE_NAME);
    if let Some(&(s0, e0)) = spans.first() {
        let mut replaced = String::with_capacity(init.len());
        replaced.push_str(&init[..bom_len + s0]);
        replaced.push_str(&format!("require(\"{MODULE_NAME}\")"));
        replaced.push_str(&init[bom_len + e0..]);
        if spans.len() > 1 {
            remove_require_lines_for(&replaced, LEGACY_MODULE_NAME)
        } else {
            replaced
        }
    } else {
        append_require(init)
    }
}

fn append_require(init: &str) -> String {
    let mut out = init.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() && !out.ends_with("\n\n") {
        out.push('\n');
    }
    out.push_str(REQUIRE_LINE);
    out.push('\n');
    out
}

fn remove_require_lines(init: &str) -> String {
    remove_require_lines_for(init, MODULE_NAME)
}

fn remove_require_lines_for(init: &str, module_name: &str) -> String {
    let has_bom = init.starts_with('\u{feff}');
    let body = strip_bom(init);
    let spans = find_module_require_spans_for(body, module_name);
    if spans.is_empty() {
        return init.to_string();
    }

    // Group matched statement-level require spans per physical line (preserving exact `\r\n` vs
    // `\n` and whether the file ends with a newline).
    let mut out = String::with_capacity(init.len());
    if has_bom {
        out.push('\u{feff}');
    }
    let mut offset = 0usize;
    while offset < body.len() {
        let line_start = offset;
        let line_end = match body[offset..].find('\n') {
            Some(rel) => offset + rel + 1,
            None => body.len(),
        };
        offset = line_end;

        let line = &body[line_start..line_end];
        let (line_no_nl, eol) = if let Some(s) = line.strip_suffix("\r\n") {
            (s, "\r\n")
        } else if let Some(s) = line.strip_suffix('\n') {
            (s, "\n")
        } else {
            (line, "")
        };

        let line_spans: Vec<(usize, usize)> = spans
            .iter()
            .copied()
            .filter(|&(s, e)| s >= line_start && e <= line_start + line_no_nl.len())
            .map(|(s, e)| (s - line_start, e - line_start))
            .collect();

        if line_spans.is_empty() {
            out.push_str(line);
            continue;
        }

        // Remove each matched statement-level `require("herdr-file-viewer")` along with ONLY the
        // separator `;` belonging to the removed call (never a trailing `;` belonging to a
        // retained user statement on the same line).
        let mut rebuilt = String::with_capacity(line_no_nl.len());
        let mut pos = 0usize;
        for (s, e) in line_spans {
            let prefix = &line_no_nl[pos..s];
            let after = &line_no_nl[e..];
            let after_ws = after.trim_start_matches([' ', '\t']);
            if let Some(after_semi) = after_ws.strip_prefix(';') {
                // `require("herdr-file-viewer"); next()` → drop our require + its trailing `;`.
                rebuilt.push_str(prefix);
                let rest = after_semi.trim_start_matches([' ', '\t']);
                pos = line_no_nl.len() - rest.len();
            } else {
                // No `;` after our require: if there is a separating `;` immediately before our
                // require (e.g. `prev(); require("herdr-file-viewer")`), drop only that separator
                // `;` and spaces between them. Otherwise drop horizontal spaces right after our
                // require so `require("herdr-file-viewer") next()` becomes `next()`.
                let prefix_trim = prefix.trim_end_matches([' ', '\t']);
                if let Some(before_semi) = prefix_trim.strip_suffix(';') {
                    rebuilt.push_str(before_semi);
                    pos = e;
                } else {
                    rebuilt.push_str(prefix);
                    pos = line_no_nl.len() - after_ws.len();
                }
            }
        }
        rebuilt.push_str(&line_no_nl[pos..]);

        // Drop the whole line only when nothing executable remains on it (and never when it opens
        // an unclosed `--[[` multi-line comment).
        let rest_trimmed = rebuilt.trim();
        let is_single_line_comment = rest_trimmed
            .strip_prefix("--")
            .is_some_and(|after| long_bracket_level(after).is_none());
        let line_now_empty = rest_trimmed.is_empty() || is_single_line_comment;
        if !line_now_empty {
            out.push_str(&rebuilt);
            out.push_str(eol);
        }
    }
    out
}

/// Find `(start, end)` byte spans of live, statement-level `require("<module_name>")` /
/// `require '<module_name>'` calls outside Lua comments and strings across the full file.
///
/// Tracks Lua statement boundaries across comments and newlines so:
/// - Leading block comments (`--[[plugins]] require("file-viewer")`) still match.
/// - Value-producing expressions — on one line (`local v = require("file-viewer")`) or
///   spanning a newline (`local v =\nrequire("file-viewer")`, `return\nrequire(...)`) — are
///   left intact.
fn find_module_require_spans_for(text: &str, module_name: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    // True at start of file, after `;`, or at the start of a new line when the previous token did
    // not leave an unfinished expression (`=`, `return`, `(`, `,`, binary/unary op). Comments do
    // not clear `stmt_start`.
    let mut stmt_start = true;
    let mut expects_expr = false;
    while i < bytes.len() {
        let tail = &text[i..];
        if bytes[i] == b'\n' {
            i += 1;
            if !expects_expr {
                stmt_start = true;
            }
            continue;
        }
        if matches!(bytes[i], b' ' | b'\t' | b'\r') {
            i += 1;
            continue;
        }
        if let Some(after) = tail.strip_prefix("--") {
            let skip = match long_bracket_level(after) {
                Some(level) => level + 2 + long_bracket_end(&after[level + 2..], level),
                None => after.find('\n').unwrap_or(after.len()),
            };
            i += 2 + skip;
            continue;
        }
        if let Some(level) = long_bracket_level(tail) {
            i += level + 2 + long_bracket_end(&tail[level + 2..], level);
            stmt_start = false;
            expects_expr = false;
            continue;
        }
        if matches!(bytes[i], b'"' | b'\'') {
            let quote = bytes[i];
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    let esc_len = text[i + 1..].chars().next().map_or(0, char::len_utf8);
                    i = (i + 1 + esc_len).min(bytes.len());
                    continue;
                }
                if bytes[i] == b'\n' {
                    break;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += text[i..].chars().next().map_or(1, char::len_utf8);
            }
            stmt_start = false;
            expects_expr = false;
            continue;
        }
        if bytes[i] == b';' {
            i += 1;
            stmt_start = true;
            expects_expr = false;
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &text[start..i];
            if ident == "require"
                && stmt_start
                && let Some(end) = match_module_require_end(text, start, module_name)
            {
                spans.push((start, end));
                i = end;
                stmt_start = false;
                expects_expr = false;
                continue;
            }
            stmt_start = false;
            expects_expr = matches!(ident, "return" | "and" | "or" | "not");
            continue;
        }
        if matches!(
            bytes[i],
            b'=' | b','
                | b'('
                | b'{'
                | b'['
                | b'+'
                | b'-'
                | b'*'
                | b'/'
                | b'%'
                | b'^'
                | b'#'
                | b'.'
                | b':'
                | b'<'
                | b'>'
                | b'~'
        ) {
            i += 1;
            stmt_start = false;
            expects_expr = true;
            continue;
        }
        i += tail.chars().next().map_or(1, char::len_utf8);
        stmt_start = false;
        expects_expr = false;
    }
    spans
}

/// If `text[start..]` is `require("<module_name>")` or `require '<module_name>'`,
/// return the byte offset immediately after the closing `)` or quote.
fn match_module_require_end(text: &str, start: usize, module_name: &str) -> Option<usize> {
    let mut pos = start + "require".len();
    let bytes = text.as_bytes();
    // Must not be part of a longer identifier (e.g. `require_all`).
    if bytes
        .get(pos)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return None;
    }
    while bytes.get(pos).is_some_and(|b| matches!(b, b' ' | b'\t')) {
        pos += 1;
    }
    let has_paren = bytes.get(pos) == Some(&b'(');
    if has_paren {
        pos += 1;
        while bytes.get(pos).is_some_and(|b| matches!(b, b' ' | b'\t')) {
            pos += 1;
        }
    }
    let quote = *bytes.get(pos)?;
    if !matches!(quote, b'"' | b'\'') {
        return None;
    }
    pos += 1;
    let rest = text.get(pos..)?;
    if !rest.starts_with(module_name) {
        return None;
    }
    pos += module_name.len();
    if bytes.get(pos) != Some(&quote) {
        return None;
    }
    pos += 1;
    if has_paren {
        while bytes.get(pos).is_some_and(|b| matches!(b, b' ' | b'\t')) {
            pos += 1;
        }
        if bytes.get(pos) != Some(&b')') {
            return None;
        }
        pos += 1;
    }
    Some(pos)
}

fn long_bracket_level(text: &str) -> Option<usize> {
    let open = text.strip_prefix('[')?;
    let level = open.len() - open.trim_start_matches('=').len();
    open[level..].starts_with('[').then_some(level)
}

fn long_bracket_end(body: &str, level: usize) -> usize {
    let close = format!("]{}]", "=".repeat(level));
    body.find(&close)
        .map_or(body.len(), |end| end + close.len())
}

fn lua_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii_control() => out.push_str(&format!("\\{:03}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn hdr(k: &Option<String>) -> &str {
    k.as_deref().unwrap_or(NONE)
}

fn render_lua(binary: &Path, keys: &KeySet) -> io::Result<String> {
    let bin_str = binary
        .to_str()
        .ok_or_else(|| err("binary path is not valid UTF-8"))?;

    let mut binds = String::new();
    for (_, _, action, key) in keys.iter() {
        if let Some(k) = key {
            binds.push_str(&format!(
                "rex.bind({}, {})\n",
                lua_quote(k),
                lua_quote(action)
            ));
        }
    }

    Ok(format!(
        r#"{MARKER} Rerun `file-viewer setup rex` to update it; edits here are overwritten.
{SPLIT_KEY_HEADER}{split_hdr}
{TAB_KEY_HEADER}{tab_hdr}
{AT_KEY_HEADER}{at_hdr}
{AT_TAB_KEY_HEADER}{at_tab_hdr}

-- Absolute path: Rex's login shell may not have the install directory on PATH.
local FV_BIN = {bin_lua}

---------------------------------------------------------------------------
-- file-viewer actions for Rex terminal.
-- Split opens beside the focused pane (honouring `open_direction` in
-- config.toml); Window opens in its own Rex window or switches to an
-- existing viewer showing the same repo root; Open-at runs `--pick-root`
-- in a centred floating layer.
---------------------------------------------------------------------------

local TERMINAL = "com.superlogical.terminal"
local SHELL = "com.superlogical.terminal.shell"
local VIEWER_LABEL = "Files"
local PICKER_LABEL = "Files-picker"

local function must(result, err)
  if err ~= nil then error(err, 0) end
  return result
end

local function trim(s)
  return (s or ""):gsub("^%s+", ""):gsub("%s+$", "")
end

local function home_dir()
  return os.getenv("HOME") or os.getenv("USERPROFILE")
end

local function url_path(s)
  if type(s) ~= "string" or s == "" then return nil end
  if s:sub(1, 7) == "file://" then
    local rest = s:sub(8)
    local slash = rest:find("/", 1, true)
    if not slash then return nil end
    s = rest:sub(slash)
    s = s:gsub("%%(%x%x)", function(h) return string.char(tonumber(h, 16)) end)
    -- Normalize `/C:/Users/...` file URLs on Windows to `C:/Users/...`.
    s = s:gsub("^/(%a:/)", "%1")
  end
  return s ~= "" and s or nil
end

-- The block the action runs for: the caller's, else the focused block of the session's
-- active window (`rex do` from a script has no block), else nil.
local function target_block(ctx)
  if ctx.block_id ~= nil then return ctx.block_id end
  local view = rex.session.view{{}}
  if not view or not view.windows then return nil end
  for _, w in ipairs(view.windows) do
    if w.window_id == view.active_window_id and w.focused_block_id then
      return w.focused_block_id
    end
  end
  return nil
end

-- Working directory of a block: foreground process, else reported pwd, else nil (no $HOME
-- fallback, so an unreadable block never falsely matches a summon from $HOME).
local function block_cwd_exact(block_id)
  if block_id ~= nil then
    local p = rex.block.call(TERMINAL, "process", {{ block_id = block_id }})
    if p and p.foreground and p.foreground.cwd and p.foreground.cwd ~= "" then
      return p.foreground.cwd
    end
    local d = rex.block.call(TERMINAL, "pwd", {{ block_id = block_id }})
    if d and d.pwd then return url_path(d.pwd) end
  end
  return nil
end

-- Working directory of the focused pane, falling back to $HOME / $USERPROFILE.
local function block_cwd(block_id)
  return block_cwd_exact(block_id) or home_dir()
end

-- Read `open_direction` (`right` | `down`) from the viewer's own config resolver.
local function split_direction()
  local ok, r = pcall(rex.exec, {{ FV_BIN, "--open-direction" }}, {{ timeout = 3 }})
  if ok and r and r.code == 0 and trim(r.stdout) == "down" then
    return "vertical"
  end
  return "horizontal"
end

-- Resolve a directory to its canonical git worktree root (same logic as the viewer).
local function resolve_root(dir)
  if not dir or dir == "" then return nil end
  local ok, r = pcall(rex.exec, {{ FV_BIN, "--print-root=" .. dir }}, {{ timeout = 3 }})
  if ok and r and r.code == 0 then
    local out = (r.stdout or ""):gsub("[\r\n]+$", "")
    if out ~= "" then return out end
  end
  return dir
end

-- First dedicated `Files` window block in this session whose root matches `target_root`, or nil.
-- Checks only windows labelled `Files` (opened by `file_viewer_tab` / `file_viewer_at_tab`),
-- never splits inside a user's workspace window.
local function find_viewer_for_root(target_root)
  if not target_root then return nil end
  local view = must(rex.session.view{{}})
  for _, w in ipairs(view.windows or {{}}) do
    if w.label == VIEWER_LABEL then
      for _, layer in ipairs(w.layers or {{}}) do
        if layer.kind == "tiled" then
          for _, b in ipairs(layer.blocks or {{}}) do
            if b.label == VIEWER_LABEL then
              local b_cwd = block_cwd_exact(b.block_id)
              if b_cwd and resolve_root(b_cwd) == target_root then
                return b
              end
            end
          end
        end
      end
    end
  end
  return nil
end

-- Approximate window size in cells so the floating picker sizes to ~82x19 cells.
local function window_cells(block_id)
  local size = block_id and rex.block.call(TERMINAL, "size", {{ block_id = block_id }})
  if not size or not size.columns or not size.rows or size.columns <= 0 or size.rows <= 0 then
    return nil
  end
  local view = rex.session.view{{}}
  local function find(node)
    if type(node) ~= "table" then return nil end
    if node.block_id == block_id and node.rect then return node.rect end
    for _, v in pairs(node) do
      local r = find(v)
      if r then return r end
    end
    return nil
  end
  local rect = view and find(view.windows) or {{ 0, 0, 1, 1 }}
  if not rect or not rect[3] or not rect[4] or rect[3] <= 0 or rect[4] <= 0 then
    return nil
  end
  return size.columns / rect[3], size.rows / rect[4]
end

-- Start the viewer in a neutral cwd ($HOME / $USERPROFILE) and pass the viewed directory via
-- `FILE_VIEWER_ROOT` so `proc::in_launch_dir` never executes external renderers or tools
-- inside an untrusted repository.
local function viewer_block(label, argv, env)
  local opts = {{ command = argv }}
  local neutral = home_dir()
  if neutral ~= nil and neutral ~= "" then opts.cwd = neutral end
  if env ~= nil then opts.env = env end
  return {{
    block = {{
      flavor = SHELL,
      label = label,
      options = opts,
    }},
  }}
end

local function open_picker_layer(ctx, placement)
  local block_id = target_block(ctx)
  local cols, rows = window_cells(block_id)
  local w = cols and math.min(0.9, 82 / cols) or 0.6
  local h = rows and math.min(0.9, 19 / rows) or 0.4
  local env = {{ FILE_VIEWER_PICK_PLACEMENT = placement }}
  if block_id ~= nil then env.FILE_VIEWER_REX_ANCHOR = block_id end
  local r = must(rex.session.new_layer{{
    bounds = {{ (1 - w) / 2, (1 - h) / 2, w, h }},
    focus = true,
    layout = viewer_block(PICKER_LABEL, {{ FV_BIN, "--pick-root" }}, env),
  }})
  return {{ block_id = r.block_ids and r.block_ids[1], opened = true }}
end

rex.action{{
  name = {split_action},
  title = "File Viewer: Open in Split",
  description = "Open the git-aware file viewer in a split beside the focused pane.",
  category = "File Viewer",
  keywords = "file viewer tree diff git split",
  run = function(ctx, args)
    local block_id = target_block(ctx)
    local root = block_cwd(block_id)
    local env = root and {{ FILE_VIEWER_ROOT = root }} or nil
    local r = must(rex.session.new_split{{
      anchor_id = block_id,
      direction = split_direction(),
      side = "after",
      focus = true,
      layout = viewer_block(VIEWER_LABEL, {{ FV_BIN }}, env),
    }})
    return {{ block_id = r.block_ids and r.block_ids[1], opened = true }}
  end,
}}

rex.action{{
  name = {tab_action},
  title = "File Viewer: Open in Window",
  description = "Open the file viewer in its own window, or focus an existing one for this repo.",
  category = "File Viewer",
  keywords = "file viewer tree diff git tab window",
  run = function(ctx, args)
    local block_id = target_block(ctx)
    local root = block_cwd(block_id)
    local existing = find_viewer_for_root(resolve_root(root))
    if existing then
      must(rex.session.focus_block{{ block_id = existing.block_id }})
      return {{ block_id = existing.block_id, opened = false }}
    end
    local env = root and {{ FILE_VIEWER_ROOT = root }} or nil
    local r = must(rex.session.new_window{{
      window_label = VIEWER_LABEL,
      focus = true,
      layout = viewer_block(VIEWER_LABEL, {{ FV_BIN }}, env),
    }})
    return {{ block_id = r.block_ids and r.block_ids[1], opened = true }}
  end,
}}

rex.action{{
  name = {at_action},
  title = "File Viewer: Open at Directory…",
  description = "Pick a directory in a floating popup, then open the file viewer there in a split.",
  category = "File Viewer",
  keywords = "file viewer open directory path split",
  run = function(ctx, args)
    return open_picker_layer(ctx, "split")
  end,
}}

rex.action{{
  name = {at_tab_action},
  title = "File Viewer: Open at Directory… (Window)",
  description = "Pick a directory in a floating popup, then open the file viewer there in a new window.",
  category = "File Viewer",
  keywords = "file viewer open directory path tab window",
  run = function(ctx, args)
    return open_picker_layer(ctx, "tab")
  end,
}}

{binds}"#,
        split_hdr = hdr(&keys.split),
        tab_hdr = hdr(&keys.tab),
        at_hdr = hdr(&keys.at),
        at_tab_hdr = hdr(&keys.at_tab),
        bin_lua = lua_quote(bin_str),
        split_action = lua_quote(SPLIT_ACTION),
        tab_action = lua_quote(TAB_ACTION),
        at_action = lua_quote(AT_ACTION),
        at_tab_action = lua_quote(AT_TAB_ACTION),
    ))
}

/// Read a file that may legitimately not exist yet. Returns `Ok(None)` ONLY on `NotFound`;
/// permission errors, invalid UTF-8, and other I/O errors are returned as `Err` so setup never
/// silently overwrites an unreadable user config.
fn read_optional_file(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(err(format!("could not read {}: {e}", path.display()))),
    }
}

fn write_backup_for(config_path: &Path, content: &str) -> io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static BACKUP_SEQ: AtomicU64 = AtomicU64::new(0);

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = config_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("init.lua");
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
        let bp = if seq == 0 {
            config_path.with_file_name(format!("{name}.hfv-backup-{secs}-{pid}"))
        } else {
            config_path.with_file_name(format!("{name}.hfv-backup-{secs}-{pid}-{seq}"))
        };
        match open_private_new(&bp) {
            Ok(mut file) => {
                file.write_all(content.as_bytes())?;
                return Ok(bp);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(err("could not create unique backup file"))
}

fn open_private_new(path: &Path) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// If `path` is a symlink (e.g. dotfiles checkout), resolve its target so atomic renames update
/// the target in place rather than detaching the symlink.
fn resolve_write_target(path: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => fs::canonicalize(path),
        _ => Ok(path.to_path_buf()),
    }
}

fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let target = resolve_write_target(path)?;
    let existing_perms = fs::metadata(&target).ok().map(|m| m.permissions());
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let pid = std::process::id();
    let mut created = None;
    for _ in 0..32 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = target.with_file_name(format!(".{name}.{pid}.{seq}.tmp"));
        match open_private_new(&tmp) {
            Ok(f) => {
                created = Some((tmp, f));
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let (tmp, mut file) =
        created.ok_or_else(|| err("could not create unique temporary config file"))?;
    if let Err(e) = file.write_all(content.as_bytes()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    drop(file);
    if let Some(perms) = existing_perms {
        let _ = fs::set_permissions(&tmp, perms);
    }
    if let Err(e) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn stash_for_uninstall(path: &Path) -> io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static STASH_SEQ: AtomicU64 = AtomicU64::new(0);

    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(MANAGED_FILE);
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = STASH_SEQ.fetch_add(1, Ordering::Relaxed);
        let stashed = path.with_file_name(format!(".{name}.{pid}.{seq}.uninstall-tmp"));
        if stashed.exists() || fs::symlink_metadata(&stashed).is_ok() {
            continue;
        }
        fs::rename(path, &stashed).map_err(|e| {
            err(format!(
                "could not stage {} for uninstall: {e}",
                path.display()
            ))
        })?;
        return Ok(stashed);
    }
    Err(err("could not pick a unique uninstall staging path"))
}

/// Restore a stashed file or symlink to `dest` without overwriting any entry created concurrently
/// while `rex config check` was running. On conflict, leaves both the user's new entry and the
/// stashed copy intact and reports the stashed recovery path.
fn restore_stashed(stashed: &Path, dest: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dest) {
        Ok(_) => Err(err(format!(
            "refusing to overwrite concurrently created {}; prior copy preserved at {}",
            dest.display(),
            stashed.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(stashed, dest),
        Err(e) => Err(e),
    }
}

/// Restore `path` to `original` ONLY if `path` still contains `expected_written` (protecting
/// concurrent user edits made while `rex config check` was running). Propagates I/O errors so
/// callers never falsely claim rollback succeeded.
fn restore_file(
    path: &Path,
    expected_written: Option<&str>,
    original: Option<&str>,
) -> io::Result<()> {
    if let Some(expected) = expected_written {
        match fs::read_to_string(path) {
            Ok(current) if current == expected => {}
            Ok(_) => {
                return Err(err(
                    "file was modified concurrently; skipped rollback to avoid losing edits",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    match original {
        Some(content) => write_atomic(path, content),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        },
    }
}

fn format_rollback_error(reason: &str, rollback_errs: &[String], backup: Option<&Path>) -> String {
    if rollback_errs.is_empty() {
        format!("{reason}\nrestored previous files")
    } else {
        let mut msg = format!(
            "{reason}\nrollback incomplete (manual recovery needed): {}",
            rollback_errs.join("; ")
        );
        if let Some(bp) = backup {
            msg.push_str(&format!("\nbackup of previous init.lua: {}", bp.display()));
        }
        msg
    }
}

fn err(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_min_rex_accepts_current_and_rejects_old() {
        assert!(require_min_rex("rex 1.0.1\napi: revision 31 (supports 0 to 31)\n").is_ok());
        assert!(require_min_rex("rex 0.1.0\napi: revision 10 (supports 0 to 10)\n").is_ok());
        let err = require_min_rex("rex 0.0.1\napi: revision 9 (supports 0 to 9)\n").unwrap_err();
        assert!(err.to_string().contains("revision 9"));
    }

    #[test]
    fn parse_key_validates_rex_notation_modifier_order_and_none() {
        assert_eq!(
            parse_key("alt+f", "--split-key").unwrap(),
            Some("alt+f".into())
        );
        assert_eq!(
            parse_key("Alt+Shift+F", "--tab-key").unwrap(),
            Some("alt+shift+f".into())
        );
        assert_eq!(
            parse_key("shift+alt+f", "--tab-key").unwrap(),
            Some("alt+shift+f".into()),
            "modifier order must canonicalize so shift+alt+f matches alt+shift+f"
        );
        assert_eq!(
            parse_key("option+f", "--split-key").unwrap(),
            Some("alt+f".into()),
            "modifier alias option must canonicalize to alt"
        );
        assert_eq!(
            parse_key("opt+shift+f", "--tab-key").unwrap(),
            Some("alt+shift+f".into())
        );
        assert_eq!(
            parse_key("control+b>cmd+f", "--split-key").unwrap(),
            Some("ctrl+b>super+f".into())
        );
        assert_eq!(
            parse_key("ctrl+b>f", "--split-key").unwrap(),
            Some("ctrl+b>f".into())
        );
        assert_eq!(parse_key("none", "--at-key").unwrap(), None);
        assert!(parse_key("", "--split-key").is_err());
        assert!(parse_key("alt + f", "--split-key").is_err());
        assert!(parse_key("alt+\"f", "--split-key").is_err());
        assert!(parse_key("ctrl+b>", "--split-key").is_err());
        assert!(parse_key("alt++f", "--split-key").is_err());
    }

    #[test]
    fn is_our_source_matches_only_the_managed_path_on_unix_and_windows() {
        let unix_managed = Path::new("/Users/alice/.config/rex/file-viewer.lua");
        assert!(is_our_source(
            "/Users/alice/.config/rex/file-viewer.lua:187",
            unix_managed
        ));
        assert!(is_our_source("file-viewer.lua:12", unix_managed));
        // An unrelated file with the same basename in another directory must NOT be exempted.
        assert!(!is_our_source(
            "/dotfiles/plugins/file-viewer.lua:10",
            unix_managed
        ));
        assert!(!is_our_source(
            "/Users/alice/.config/rex/tsk.lua:42",
            unix_managed
        ));

        let win_managed = Path::new(r"C:\Users\alice\AppData\Roaming\rex\file-viewer.lua");
        assert!(is_our_source(
            r"C:\Users\alice\AppData\Roaming\rex\file-viewer.lua:187",
            win_managed
        ));
        assert!(is_our_source(
            r"C:\Users\alice\AppData\Roaming\rex\file-viewer.lua:187:12",
            win_managed
        ));
        assert!(!is_our_source(
            r"C:\Users\alice\AppData\Roaming\rex\init.lua:10",
            win_managed
        ));
        assert!(!is_our_source(r"D:\other\file-viewer.lua:5", win_managed));
    }

    #[cfg(unix)]
    #[test]
    fn live_rex_call_with_kills_stalled_config_check_within_timeout() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("hfv-setup-timeout-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("entered");
        let stall_rex = dir.join("fake-rex-stall");
        fs::write(
            &stall_rex,
            format!(
                "#!/bin/sh\n\
                 printf 'entered' > '{}'\n\
                 exec sleep 60\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&stall_rex, fs::Permissions::from_mode(0o755)).unwrap();

        let started = Instant::now();
        let err = live_rex_call_with(
            &stall_rex.into_os_string(),
            &["config", "check"],
            Duration::from_millis(150),
        )
        .expect_err("stalled config check must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "live_rex_call_with waited too long: {:?}",
            started.elapsed()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn requires_module_ignores_comments_and_matches_live_require() {
        assert!(!requires_module("-- require(\"file-viewer\")\n"));
        assert!(!requires_module("--[[ require(\"file-viewer\") ]]\n"));
        assert!(requires_module("require(\"file-viewer\")\n"));
        assert!(requires_module("require 'file-viewer'\n"));
        assert!(requires_module("  require(\"file-viewer\") -- comment\n"));
    }

    #[test]
    fn remove_require_lines_preserves_bom_crlf_comments_and_inline_statements() {
        // Untouched CRLF file without trailing newline stays byte-for-byte identical.
        let untouched = "local x = 1\r\nlocal y = 2";
        assert_eq!(remove_require_lines(untouched), untouched);

        // Multi-line comment containing require is untouched.
        let commented = "--[[\nrequire(\"file-viewer\")\n]]\nlocal ok = true\n";
        assert_eq!(remove_require_lines(commented), commented);

        // BOM + standalone require removes only the require and keeps BOM + rest.
        let bom_init = "\u{feff}require(\"file-viewer\")\r\nlocal keep = 1\r\n";
        assert_eq!(remove_require_lines(bom_init), "\u{feff}local keep = 1\r\n");

        // Unrelated command on the same line survives uninstall, WITH its own trailing semicolon
        // preserved so a following `(get_handler())()` line is not misparsed as call arguments.
        let inline = "require(\"file-viewer\"); setup();\n(get_handler())()\n";
        assert_eq!(
            remove_require_lines(inline),
            "setup();\n(get_handler())()\n"
        );

        // Preceding statement with separating `;` keeps the preceding statement cleanly.
        let after_stmt = "setup(); require(\"file-viewer\")\n";
        assert_eq!(remove_require_lines(after_stmt), "setup()\n");

        // Value-producing require expressions (single-line or across newlines) are NOT
        // statement-level and must remain intact.
        let expr = "if false then local viewer = require(\"file-viewer\") end\n";
        assert_eq!(remove_require_lines(expr), expr);
        let multiline_expr = "local viewer =\nrequire(\"file-viewer\")\n";
        assert_eq!(remove_require_lines(multiline_expr), multiline_expr);

        // A leading inline block comment before a live statement-level require is still detected
        // and removed cleanly while leaving the comment intact.
        let leading_block = "--[[plugins]] require(\"file-viewer\")\n";
        assert!(requires_module(leading_block));
        assert_eq!(remove_require_lines(leading_block), "--[[plugins]] \n");

        // Multi-byte UTF-8 outside comments/strings and escaped UTF-8 inside strings must never
        // panic on char boundaries.
        let utf8 = "local café = \"x\\é\"\nrequire(\"file-viewer\")\n";
        assert_eq!(remove_require_lines(utf8), "local café = \"x\\é\"\n");
    }

    #[test]
    fn recorded_keys_canonicalizes_older_modifier_order() {
        let managed = "\
-- Managed by file-viewer setup rex.
-- split-key: shift+alt+x
-- tab-key: alt+shift+f
-- at-key: none
-- at-tab-key: none
";
        let rec = recorded_keys(managed);
        assert_eq!(rec.split.as_deref(), Some("alt+shift+x"));
    }

    #[test]
    fn lua_quote_escapes_special_and_zero_pads_ascii_controls() {
        assert_eq!(lua_quote(r#"C:\Users\a "b""#), r#""C:\\Users\\a \"b\"""#);
        // `\x01` followed by `'0'` must become `"\0010"`, NOT `"\10"` (newline in Lua).
        assert_eq!(lua_quote("\x010"), r#""\0010""#);
    }

    #[test]
    fn config_path_honors_rex_config_then_xdg_then_home() {
        let abs_override = if cfg!(windows) {
            r"C:\custom\rex\init.lua"
        } else {
            "/custom/rex/init.lua"
        };
        let p = resolve_rex_config_path_with(cfg!(windows), |k| match k {
            "REX_CONFIG" => Some(OsString::from(abs_override)),
            "XDG_CONFIG_HOME" => Some(OsString::from("/xdg")),
            _ => None,
        })
        .unwrap();
        assert_eq!(p, PathBuf::from(abs_override));

        let p = resolve_rex_config_path_with(false, |k| match k {
            "XDG_CONFIG_HOME" => Some(OsString::from("/xdg")),
            "HOME" => Some(OsString::from("/home/u")),
            _ => None,
        })
        .unwrap();
        assert_eq!(p, PathBuf::from("/xdg/rex/init.lua"));

        let p = resolve_rex_config_path_with(false, |k| match k {
            "HOME" => Some(OsString::from("/home/u")),
            _ => None,
        })
        .unwrap();
        assert_eq!(p, PathBuf::from("/home/u/.config/rex/init.lua"));
    }
}
