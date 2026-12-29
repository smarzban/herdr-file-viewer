//! Rex host seam — read-only queries (`block ls`, `block call`), layout commands (`zoom`,
//! `split`, `run`), and host environment detection for running inside Rex terminal.
//!
//! Mirrors [`crate::herdr`]: every external `rex` subprocess runs with `--autostart=false`
//! (never boots a missing Rex server), runs in the launch directory via [`crate::proc::in_launch_dir`]
//! (never inside an untrusted viewed repository), and obeys a bounded wait budget.

use crate::proc::CaptureError;
use crate::worktree::Worktree;
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

/// Standard macOS helper path inside `Rex.app` when `rex` is not on a non-interactive `PATH`.
#[cfg(target_os = "macos")]
const MACOS_REX_APP_CLI: &str =
    "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex";

/// Maximum wait for a single interactive `rex` call (`Z` zoom, `W` overlay query).
const REX_TIMEOUT: Duration = Duration::from_secs(5);

/// Total wall-clock budget for the `W` worktree overlay across all blocks in a session.
const OVERLAY_TOTAL_BUDGET: Duration = Duration::from_millis(1500);

/// Maximum number of terminal blocks inspected for the `W` worktree overlay.
const MAX_OVERLAY_BLOCKS: usize = 32;

/// Environment variable pointing at the Rex session hosting this pane.
pub const SESSION_ENV: &str = "REX_SESSION";
/// Environment variable pointing at the Rex block hosting this pane.
pub const BLOCK_ENV: &str = "REX_BLOCK";
/// Optional override for the `rex` binary path (matches `rex-grokbot-bridge`).
pub const BIN_ENV: &str = "REX_BIN";

/// Whether the process environment indicates it was launched inside a herdr-managed pane or popup.
///
/// Deliberately excludes `HERDR_BIN_PATH` alone (which a user could export in a shell profile to
/// locate the `herdr` binary) so a global binary-path override never misclassifies a Rex or
/// standalone terminal as a herdr pane.
pub fn is_herdr_env(get: impl Fn(&str) -> Option<String>) -> bool {
    let non_empty = |k: &str| get(k).is_some_and(|v| !v.is_empty());
    get("HERDR_ENV").as_deref() == Some("1")
        || non_empty("HERDR_PANE_ID")
        || non_empty("HERDR_PLUGIN_CONTEXT_JSON")
        || non_empty("HERDR_PLUGIN_CONFIG_DIR")
}

/// Whether the process environment indicates it was launched inside a Rex terminal block.
pub fn is_rex_env(get: impl Fn(&str) -> Option<String>) -> bool {
    let non_empty = |k: &str| get(k).is_some_and(|v| !v.is_empty());
    non_empty(SESSION_ENV) || non_empty(BLOCK_ENV)
}

/// Which multiplexer host (if any) owns this viewer process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedHost {
    Herdr,
    Rex,
    Standalone,
}

/// Detect the active host from environment variables.
///
/// Herdr wins if both environments are somehow nested (e.g. a herdr session opened inside Rex),
/// because the immediate parent managing the viewer's split pane is herdr.
pub fn detect_host(get: impl Fn(&str) -> Option<String>) -> DetectedHost {
    if is_herdr_env(&get) {
        DetectedHost::Herdr
    } else if is_rex_env(&get) {
        DetectedHost::Rex
    } else {
        DetectedHost::Standalone
    }
}

/// Host seam for invoking `rex --autostart=false <args…>`.
pub trait RexCli {
    /// Run `rex --autostart=false <args…>` and return stdout on exit 0.
    fn run_json(&self, args: &[&str]) -> io::Result<String>;

    /// Run `rex --autostart=false <args…>` bounded to at most `timeout`.
    ///
    /// Default delegates to [`run_json`](Self::run_json) for simple test stubs; [`LiveRex`]
    /// enforces the tighter per-call timeout so multi-call overlays obey one total budget.
    fn run_json_with_timeout(&self, args: &[&str], _timeout: Duration) -> io::Result<String> {
        self.run_json(args)
    }

    /// Run `rex --autostart=false <args…>` when only success/failure matters.
    fn run(&self, args: &[&str]) -> io::Result<()> {
        self.run_json(args).map(|_| ())
    }
}

/// Subprocess execution seam for [`LiveRex`], injected in tests so no real `rex` is needed.
pub trait RexRunner {
    fn run(&self, program: &OsString, args: &[&str]) -> io::Result<Output>;

    /// Run with an explicit timeout override (in addition to any default runner timeout).
    fn run_with_timeout(
        &self,
        program: &OsString,
        args: &[&str],
        _timeout: Option<Duration>,
    ) -> io::Result<Output> {
        self.run(program, args)
    }
}

/// Real subprocess runner: always prepends `--autostart=false`, runs in the launch dir, and
/// enforces an optional bounded timeout via [`crate::proc::capture`].
#[derive(Default)]
pub struct RealRexRunner {
    timeout: Option<Duration>,
}

impl RealRexRunner {
    fn build_command(program: &OsString, args: &[&str]) -> Command {
        let mut command = crate::proc::command(program);
        command.arg("--autostart=false").args(args);
        command
    }

    fn exec(
        &self,
        program: &OsString,
        args: &[&str],
        timeout: Option<Duration>,
    ) -> io::Result<Output> {
        let effective = match (self.timeout, timeout) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let started = Instant::now();
        let mut command = Self::build_command(program, args);
        let captured = crate::proc::capture(&mut command, u64::MAX, &|| {
            effective.is_some_and(|t| started.elapsed() >= t)
        })
        .map_err(|error| match error {
            CaptureError::NotStarted => io::Error::other("rex could not be started"),
            CaptureError::GaveUp => io::ErrorKind::TimedOut.into(),
        })?;
        Ok(Output {
            status: captured
                .status
                .ok_or_else(|| io::Error::other("rex's exit status is unknown"))?,
            stdout: captured.stdout,
            stderr: Vec::new(),
        })
    }
}

impl RexRunner for RealRexRunner {
    fn run(&self, program: &OsString, args: &[&str]) -> io::Result<Output> {
        self.exec(program, args, None)
    }

    fn run_with_timeout(
        &self,
        program: &OsString,
        args: &[&str],
        timeout: Option<Duration>,
    ) -> io::Result<Output> {
        self.exec(program, args, timeout)
    }
}

/// Live `rex` CLI adapter.
pub struct LiveRex<R: RexRunner = RealRexRunner> {
    program: OsString,
    runner: R,
}

impl LiveRex<RealRexRunner> {
    /// Interactive `rex` adapter with [`REX_TIMEOUT`] (5 s).
    pub fn from_env() -> Self {
        Self::from_env_waiting(Some(REX_TIMEOUT))
    }

    /// Patient `rex` adapter (no short timeout) for spawn handoffs like `--pick-root`.
    pub fn patient_from_env() -> Self {
        Self::from_env_waiting(None)
    }

    fn from_env_waiting(timeout: Option<Duration>) -> Self {
        Self {
            program: resolve_program_from_env(),
            runner: RealRexRunner { timeout },
        }
    }
}

impl<R: RexRunner> LiveRex<R> {
    pub fn with_runner(program: impl Into<OsString>, runner: R) -> Self {
        Self {
            program: program.into(),
            runner,
        }
    }
}

impl<R: RexRunner> LiveRex<R> {
    fn finish_output(out: Output) -> io::Result<String> {
        if !out.status.success() {
            let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(io::Error::other(if detail.is_empty() {
                "rex exited non-zero".to_string()
            } else {
                detail
            }));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl<R: RexRunner> RexCli for LiveRex<R> {
    fn run_json(&self, args: &[&str]) -> io::Result<String> {
        Self::finish_output(self.runner.run(&self.program, args)?)
    }

    fn run_json_with_timeout(&self, args: &[&str], timeout: Duration) -> io::Result<String> {
        Self::finish_output(
            self.runner
                .run_with_timeout(&self.program, args, Some(timeout))?,
        )
    }
}

/// Resolve the `rex` CLI binary path from the live environment.
///
/// Order: `$REX_BIN` (if non-empty — always honored so explicit overrides never silently fall
/// through to a different `rex`) → `rex` on `$PATH` → macOS `Rex.app` bundled CLI → bare `"rex"`.
pub fn resolve_program_from_env() -> OsString {
    resolve_program(
        std::env::var(BIN_ENV).ok(),
        std::env::var_os("PATH"),
        Path::is_file,
    )
}

/// Pure resolver for the `rex` binary path, testable with injected env & filesystem predicate.
pub fn resolve_program(
    rex_bin_env: Option<String>,
    path_env: Option<OsString>,
    exists: impl Fn(&Path) -> bool,
) -> OsString {
    if let Some(p) = rex_bin_env.filter(|s| !s.is_empty()) {
        return OsString::from(p);
    }
    if let Some(path_var) = path_env {
        let exe_name = if cfg!(windows) { "rex.exe" } else { "rex" };
        for dir in std::env::split_paths(&path_var) {
            if !crate::proc::is_absolute_program_path(dir.as_os_str(), cfg!(windows)) {
                continue;
            }
            let cand = dir.join(exe_name);
            if exists(&cand) {
                return cand.into_os_string();
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let bundle = Path::new(MACOS_REX_APP_CLI);
        if exists(bundle) {
            return bundle.as_os_str().to_os_string();
        }
    }
    OsString::from("rex")
}

// ---- Worktree picker overlay (W) ----------------------------------------------------

/// One terminal block returned by `rex block ls --json`.
#[derive(Debug, Deserialize)]
struct RexBlockEntry {
    #[serde(default)]
    block_id: Option<String>,
    #[serde(default)]
    flavor: Option<String>,
    #[serde(default)]
    placement: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct RexBlockList {
    #[serde(default)]
    blocks: Vec<RexBlockEntry>,
}

/// One status record from `rex block call program_status`.
#[derive(Debug, Deserialize)]
struct RexProgramStatusRecord {
    #[serde(default)]
    state: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct RexProgramStatus {
    #[serde(default)]
    records: Vec<RexProgramStatusRecord>,
}

/// Response from `rex block call process`.
#[derive(Debug, Deserialize, Default)]
struct RexProcessInfo {
    #[serde(default)]
    foreground: Option<RexForegroundProcess>,
}

#[derive(Debug, Deserialize, Default)]
struct RexForegroundProcess {
    #[serde(default)]
    cwd: Option<String>,
}

/// Response from `rex block call pwd`.
#[derive(Debug, Deserialize, Default)]
struct RexPwdInfo {
    #[serde(default)]
    pwd: Option<String>,
}

/// One Rex terminal block reporting an OSC 7501 program status and a working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RexAgentPane {
    pub cwd: PathBuf,
    pub state: String,
}

/// Priority rank for combining multiple agent statuses in the same worktree (higher wins).
fn status_priority(state: &str) -> u8 {
    match state {
        "working" => 5,
        "blocked" => 4,
        "error" => 3,
        "done" => 2,
        "idle" => 1,
        _ => 0,
    }
}

/// Extract the highest-priority non-empty program status from `block call program_status` JSON.
///
/// Matches Rex's `program_status` contract: unknown non-empty state strings normalize to `"idle"`.
pub fn parse_program_status(json: &str) -> Option<String> {
    let parsed: RexProgramStatus = serde_json::from_str(json).ok()?;
    parsed
        .records
        .into_iter()
        .filter_map(|r| r.state)
        .filter(|s| !s.is_empty())
        .map(|s| match s.as_str() {
            "working" | "blocked" | "error" | "done" | "idle" => s,
            _ => "idle".to_string(),
        })
        .max_by_key(|s| status_priority(s))
}

/// Extract the working directory from `block call process` JSON.
pub fn parse_process_cwd(json: &str) -> Option<PathBuf> {
    let parsed: RexProcessInfo = serde_json::from_str(json).ok()?;
    parsed
        .foreground
        .and_then(|f| f.cwd)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Decode a `file://host/path` URL or plain path from `block call pwd` JSON.
pub fn parse_pwd_cwd(json: &str) -> Option<PathBuf> {
    let parsed: RexPwdInfo = serde_json::from_str(json).ok()?;
    let raw = parsed.pwd.filter(|s| !s.is_empty())?;
    decode_pwd_value(&raw, cfg!(windows))
}

fn decode_pwd_value(raw: &str, windows: bool) -> Option<PathBuf> {
    let path_str = if let Some(rest) = raw.strip_prefix("file://") {
        // Require a path slash after the host component; bare `file://hostname` has no path.
        let slash = rest.find('/')?;
        let decoded = percent_decode(&rest[slash..]);
        if windows {
            strip_windows_url_slash(&decoded).to_string()
        } else {
            decoded
        }
    } else {
        raw.to_string()
    };
    (!path_str.is_empty()).then(|| PathBuf::from(path_str))
}

/// Turn `/C:/Users/…` (file URL form on Windows) into `C:/Users/…` so it matches Windows worktree
/// roots returned by `git worktree list`.
fn strip_windows_url_slash(path: &str) -> &str {
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes.len() == 3 || bytes[3] == b'/')
    {
        &path[1..]
    } else {
        path
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Map Rex agent panes onto `worktrees`, returning `(per_row_statuses, preferred_worktree_path)`.
///
/// Each pane's `cwd` matches the deepest worktree root that is a prefix of `cwd` (canonicalized
/// when possible so `/tmp` vs `/private/tmp` symlinks match). When multiple agents occupy the same
/// worktree, the highest-priority status wins (`working` > `blocked` > `error` > `done` > `idle`).
/// For pre-selection: if a single worktree has the highest-priority active status (preferring
/// `working`/`blocked`, then unique overall), pre-select it; otherwise `None` (caller keeps the
/// current worktree).
pub fn worktree_overlay(
    worktrees: &[Worktree],
    agents: &[RexAgentPane],
) -> (Vec<Option<String>>, Option<PathBuf>) {
    if agents.is_empty() {
        return (vec![None; worktrees.len()], None);
    }
    let canon_wts: Vec<(usize, PathBuf)> = worktrees
        .iter()
        .enumerate()
        .map(|(idx, w)| {
            let canon = w.path.canonicalize().unwrap_or_else(|_| w.path.clone());
            (idx, canon)
        })
        .collect();

    let mut best_by_idx: HashMap<usize, String> = HashMap::new();
    for agent in agents {
        let canon_cwd = agent
            .cwd
            .canonicalize()
            .unwrap_or_else(|_| agent.cwd.clone());
        // Deepest matching worktree root wins (handles nested worktrees cleanly).
        let matched = canon_wts
            .iter()
            .filter(|(_, wt)| canon_cwd.starts_with(wt))
            .max_by_key(|(_, wt)| wt.components().count())
            .map(|(idx, _)| *idx);
        if let Some(idx) = matched {
            let replace = best_by_idx
                .get(&idx)
                .is_none_or(|cur| status_priority(&agent.state) > status_priority(cur));
            if replace {
                best_by_idx.insert(idx, agent.state.clone());
            }
        }
    }

    let statuses: Vec<Option<String>> = (0..worktrees.len())
        .map(|i| best_by_idx.get(&i).cloned())
        .collect();

    // Pre-select: unique worktree with highest status priority if non-empty.
    let preferred = if best_by_idx.len() == 1 {
        best_by_idx
            .keys()
            .next()
            .map(|&idx| worktrees[idx].path.clone())
    } else if let Some(&max_prio) = best_by_idx
        .values()
        .map(|s| status_priority(s))
        .max()
        .as_ref()
    {
        let top: Vec<usize> = best_by_idx
            .iter()
            .filter(|(_, s)| status_priority(s) == max_prio)
            .map(|(&i, _)| i)
            .collect();
        (top.len() == 1).then(|| worktrees[top[0]].path.clone())
    } else {
        None
    };

    (statuses, preferred)
}

/// Query Rex for live agent panes in `session_id` (excluding `our_block_id`) and map them onto
/// `worktrees`. Bounded by [`OVERLAY_TOTAL_BUDGET`] and [`MAX_OVERLAY_BLOCKS`] — every individual
/// `rex` call receives only the remaining time in the shared budget so `W` cannot stall past 1.5 s
/// even when Rex is slow. Degrades cleanly on any Rex error.
pub fn query_worktree_overlay(
    rex: &dyn RexCli,
    worktrees: &[Worktree],
    session_id: Option<&str>,
    our_block_id: Option<&str>,
) -> (Vec<Option<String>>, Option<PathBuf>) {
    query_worktree_overlay_with_clock(
        rex,
        worktrees,
        session_id,
        our_block_id,
        OVERLAY_TOTAL_BUDGET,
        &Instant::now,
    )
}

fn query_worktree_overlay_with_clock(
    rex: &dyn RexCli,
    worktrees: &[Worktree],
    session_id: Option<&str>,
    our_block_id: Option<&str>,
    budget: Duration,
    now: &dyn Fn() -> Instant,
) -> (Vec<Option<String>>, Option<PathBuf>) {
    let deadline = now() + budget;
    let remaining = |deadline: Instant| {
        let left = deadline.saturating_duration_since(now());
        (!left.is_zero()).then_some(left)
    };
    let Some(rem) = remaining(deadline) else {
        return (vec![None; worktrees.len()], None);
    };
    let mut ls_args: Vec<&str> = vec!["block", "ls", "--json"];
    if let Some(sid) = session_id.filter(|s| !s.is_empty() && crate::launch::is_flag_safe(s)) {
        ls_args.extend(["-s", sid]);
    }
    let Ok(blocks_json) = rex.run_json_with_timeout(&ls_args, rem) else {
        return (vec![None; worktrees.len()], None);
    };
    let blocks = serde_json::from_str::<RexBlockList>(&blocks_json)
        .map(|b| b.blocks)
        .unwrap_or_default();

    let mut agents = Vec::new();
    for entry in blocks
        .into_iter()
        .filter(|b| b.flavor.as_deref() == Some("com.superlogical.terminal.shell"))
        .filter(|b| b.placement.as_deref().unwrap_or("placed") == "placed")
        .take(MAX_OVERLAY_BLOCKS)
    {
        let Some(rem) = remaining(deadline) else {
            break;
        };
        let Some(bid) = entry
            .block_id
            .filter(|id| !id.is_empty() && crate::launch::is_flag_safe(id))
        else {
            continue;
        };
        if our_block_id.is_some_and(|ours| ours == bid) {
            continue;
        }
        let mut status_args: Vec<&str> = vec!["block", "call", "-b", &bid];
        if let Some(sid) = session_id.filter(|s| !s.is_empty() && crate::launch::is_flag_safe(s)) {
            status_args.extend(["-s", sid]);
        }
        status_args.push("program_status");
        let Some(state) = rex
            .run_json_with_timeout(&status_args, rem)
            .ok()
            .and_then(|s| parse_program_status(&s))
        else {
            continue;
        };

        let Some(rem) = remaining(deadline) else {
            break;
        };
        let mut proc_args: Vec<&str> = vec!["block", "call", "-b", &bid];
        if let Some(sid) = session_id.filter(|s| !s.is_empty() && crate::launch::is_flag_safe(s)) {
            proc_args.extend(["-s", sid]);
        }
        proc_args.push("process");
        let cwd = rex
            .run_json_with_timeout(&proc_args, rem)
            .ok()
            .and_then(|s| parse_process_cwd(&s))
            .or_else(|| {
                let rem = remaining(deadline)?;
                let mut pwd_args: Vec<&str> = vec!["block", "call", "-b", &bid];
                if let Some(sid) =
                    session_id.filter(|s| !s.is_empty() && crate::launch::is_flag_safe(s))
                {
                    pwd_args.extend(["-s", sid]);
                }
                pwd_args.push("pwd");
                rex.run_json_with_timeout(&pwd_args, rem)
                    .ok()
                    .and_then(|s| parse_pwd_cwd(&s))
            });
        if let Some(cwd) = cwd {
            agents.push(RexAgentPane { cwd, state });
        }
    }

    worktree_overlay(worktrees, &agents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn wt(path: &str, current: bool) -> Worktree {
        Worktree {
            path: PathBuf::from(path),
            branch: Some("main".into()),
            detached: false,
            is_current: current,
            is_prunable: false,
        }
    }

    #[test]
    fn host_detection_prefers_herdr_then_rex_then_standalone() {
        assert_eq!(
            detect_host(|k| (k == "HERDR_ENV").then(|| "1".into())),
            DetectedHost::Herdr
        );
        assert_eq!(
            detect_host(|k| match k {
                "HERDR_ENV" => Some("1".into()),
                "REX_SESSION" => Some("session:1".into()),
                _ => None,
            }),
            DetectedHost::Herdr
        );
        assert_eq!(
            detect_host(|k| (k == "REX_SESSION").then(|| "session:1".into())),
            DetectedHost::Rex
        );
        assert_eq!(
            detect_host(|k| (k == "REX_BLOCK").then(|| "block:1".into())),
            DetectedHost::Rex
        );
        assert_eq!(detect_host(|_| None), DetectedHost::Standalone);
        assert_eq!(
            detect_host(|k| (k == "HERDR_PLUGIN_CONFIG_DIR").then(|| "/tmp/cfg".into())),
            DetectedHost::Herdr
        );
        // HERDR_BIN_PATH alone (a binary location override) must NOT claim a standalone or Rex
        // terminal as a herdr pane.
        assert_eq!(
            detect_host(|k| (k == "HERDR_BIN_PATH").then(|| "/usr/local/bin/herdr".into())),
            DetectedHost::Standalone
        );
        assert_eq!(
            detect_host(|k| match k {
                "HERDR_BIN_PATH" => Some("/usr/local/bin/herdr".into()),
                "REX_SESSION" => Some("session:1".into()),
                _ => None,
            }),
            DetectedHost::Rex
        );
        assert_eq!(
            detect_host(|k| (k == "HERDR_ENV").then(|| "0".into())),
            DetectedHost::Standalone
        );
    }

    #[test]
    fn resolve_program_prefers_rex_bin_then_path_then_default() {
        // Explicit $REX_BIN is always honored even when `exists` returns false (no silent
        // fallthrough to PATH or Rex.app).
        assert_eq!(
            resolve_program(
                Some("/custom/rex".into()),
                Some(OsString::from("/usr/bin")),
                |_| false
            ),
            OsString::from("/custom/rex")
        );
        let exe_name = if cfg!(windows) { "rex.exe" } else { "rex" };
        let fake_bin = if cfg!(windows) {
            r"C:\fake\bin"
        } else {
            "/fake/bin"
        };
        let expected_path = Path::new(fake_bin).join(exe_name);
        let relative_and_abs = std::env::join_paths([Path::new("."), Path::new(fake_bin)]).unwrap();
        assert_eq!(
            resolve_program(None, Some(relative_and_abs), |p| {
                p == Path::new(".").join(exe_name) || p == expected_path
            }),
            expected_path.into_os_string(),
            "relative PATH entries (like '.') must be skipped so an untrusted cwd cannot hijack rex"
        );
        assert_eq!(
            resolve_program(None, None, |_| false),
            OsString::from("rex")
        );
    }

    #[test]
    fn parse_program_status_picks_highest_priority_record_and_normalizes_unknown() {
        let json = r#"{"records":[{"state":"idle"},{"state":"working"},{"state":"done"}]}"#;
        assert_eq!(parse_program_status(json), Some("working".into()));
        assert_eq!(
            parse_program_status(r#"{"records":[{"state":"future_state"}]}"#),
            Some("idle".into())
        );
        assert_eq!(parse_program_status(r#"{"records":[]}"#), None);
        assert_eq!(parse_program_status("not json"), None);
    }

    #[test]
    fn parse_pwd_decodes_file_urls_rejects_host_only_and_handles_windows_drives() {
        assert_eq!(
            parse_pwd_cwd(r#"{"pwd":"file://mac.local/Users/saeed/My%20Repo"}"#),
            Some(PathBuf::from("/Users/saeed/My Repo"))
        );
        assert_eq!(
            parse_pwd_cwd(r#"{"pwd":"file://hostname"}"#),
            None,
            "host-only file URL without a path slash must not become a relative path"
        );
        assert_eq!(
            decode_pwd_value("file:///C:/Users/alice/repo", true),
            Some(PathBuf::from("C:/Users/alice/repo"))
        );
        assert_eq!(
            parse_pwd_cwd(r#"{"pwd":"/plain/path"}"#),
            Some(PathBuf::from("/plain/path"))
        );
        assert_eq!(parse_pwd_cwd(r#"{}"#), None);
    }

    #[test]
    fn worktree_overlay_matches_subdirs_and_prefers_working_agent() {
        let worktrees = vec![wt("/repo/main", true), wt("/repo/wt-a", false)];
        let agents = vec![
            RexAgentPane {
                cwd: PathBuf::from("/repo/main/src"),
                state: "idle".into(),
            },
            RexAgentPane {
                cwd: PathBuf::from("/repo/wt-a/crates/cli"),
                state: "working".into(),
            },
        ];
        let (statuses, preferred) = worktree_overlay(&worktrees, &agents);
        assert_eq!(statuses, vec![Some("idle".into()), Some("working".into())]);
        assert_eq!(preferred, Some(PathBuf::from("/repo/wt-a")));
    }

    struct StubRex {
        replies: HashMap<String, String>,
        calls: RefCell<Vec<(Vec<String>, Option<Duration>)>>,
    }

    impl RexCli for StubRex {
        fn run_json(&self, args: &[&str]) -> io::Result<String> {
            let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let key = owned.join(" ");
            self.calls.borrow_mut().push((owned, None));
            self.replies
                .get(&key)
                .cloned()
                .ok_or_else(|| io::Error::other(format!("unexpected call: {key}")))
        }

        fn run_json_with_timeout(&self, args: &[&str], timeout: Duration) -> io::Result<String> {
            let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let key = owned.join(" ");
            self.calls.borrow_mut().push((owned, Some(timeout)));
            self.replies
                .get(&key)
                .cloned()
                .ok_or_else(|| io::Error::other(format!("unexpected call: {key}")))
        }
    }

    #[test]
    fn query_worktree_overlay_skips_own_block_plain_shells_and_falls_back_to_pwd() {
        let mut replies = HashMap::new();
        replies.insert(
            "block ls --json -s session:s1".into(),
            r#"{"blocks":[
                {"block_id":"block:self","flavor":"com.superlogical.terminal.shell","placement":"placed"},
                {"block_id":"block:plain","flavor":"com.superlogical.terminal.shell","placement":"placed"},
                {"block_id":"block:agent","flavor":"com.superlogical.terminal.shell","placement":"placed"},
                {"block_id":"block:pwd-only","flavor":"com.superlogical.terminal.shell","placement":"placed"}
            ]}"#
            .into(),
        );
        replies.insert(
            "block call -b block:plain -s session:s1 program_status".into(),
            r#"{"records":[]}"#.into(),
        );
        replies.insert(
            "block call -b block:agent -s session:s1 program_status".into(),
            r#"{"records":[{"state":"blocked"}]}"#.into(),
        );
        replies.insert(
            "block call -b block:agent -s session:s1 process".into(),
            r#"{"foreground":{"cwd":"/repo/wt-a/sub"}}"#.into(),
        );
        replies.insert(
            "block call -b block:pwd-only -s session:s1 program_status".into(),
            r#"{"records":[{"state":"working"}]}"#.into(),
        );
        replies.insert(
            "block call -b block:pwd-only -s session:s1 process".into(),
            r#"{"foreground":{}}"#.into(),
        );
        replies.insert(
            "block call -b block:pwd-only -s session:s1 pwd".into(),
            r#"{"pwd":"file://host/repo/wt-b/sub"}"#.into(),
        );
        let stub = StubRex {
            replies,
            calls: RefCell::new(Vec::new()),
        };
        let worktrees = vec![
            wt("/repo/main", true),
            wt("/repo/wt-a", false),
            wt("/repo/wt-b", false),
        ];
        let (statuses, preferred) =
            query_worktree_overlay(&stub, &worktrees, Some("session:s1"), Some("block:self"));
        assert_eq!(
            statuses,
            vec![None, Some("blocked".into()), Some("working".into())]
        );
        assert_eq!(preferred, Some(PathBuf::from("/repo/wt-b")));

        let calls = stub.calls.borrow();
        // Viewer's own block must NEVER be queried at all.
        assert!(
            !calls
                .iter()
                .any(|(c, _)| c.contains(&"block:self".to_string())),
            "must never query own block: {calls:?}"
        );
        // Plain shell without program_status must not trigger a `process` call.
        assert!(!calls.iter().any(|(c, _)| {
            c.contains(&"block:plain".to_string()) && c.contains(&"process".to_string())
        }));
        // Every call must receive a per-call timeout bounded by OVERLAY_TOTAL_BUDGET.
        assert!(
            calls
                .iter()
                .all(|(_, t)| t.is_some_and(|d| d <= OVERLAY_TOTAL_BUDGET)),
            "all overlay calls must be budget-bounded: {calls:?}"
        );
    }

    #[test]
    fn query_worktree_overlay_shrinks_timeouts_skips_pwd_and_later_blocks_on_expiry() {
        use std::cell::Cell;

        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let budget = Duration::from_millis(1500);

        // Recording RexRunner wired through real LiveRex to prove both shrinking per-call
        // remaining budgets AND LiveRex::run_json_with_timeout forwarding them to RexRunner.
        struct ClockRunner<'a> {
            clock: &'a Cell<Instant>,
            recorded: RefCell<Vec<(Vec<String>, Option<Duration>)>>,
        }
        impl RexRunner for ClockRunner<'_> {
            fn run(&self, _program: &OsString, _args: &[&str]) -> io::Result<Output> {
                panic!("overlay must call run_with_timeout, never unbounded run")
            }
            fn run_with_timeout(
                &self,
                _program: &OsString,
                args: &[&str],
                timeout: Option<Duration>,
            ) -> io::Result<Output> {
                let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
                self.recorded.borrow_mut().push((owned, timeout));
                let stdout = match args {
                    ["block", "ls", "--json"] => {
                        self.clock
                            .set(self.clock.get() + Duration::from_millis(400));
                        r#"{"blocks":[
                            {"block_id":"block:slow","flavor":"com.superlogical.terminal.shell","placement":"placed"},
                            {"block_id":"block:second","flavor":"com.superlogical.terminal.shell","placement":"placed"}
                        ]}"#
                    }
                    ["block", "call", "-b", "block:slow", "program_status"] => {
                        self.clock
                            .set(self.clock.get() + Duration::from_millis(300));
                        r#"{"records":[{"state":"working"}]}"#
                    }
                    ["block", "call", "-b", "block:slow", "process"] => {
                        // Exhaust the remaining 800 ms of the 1500 ms budget.
                        self.clock
                            .set(self.clock.get() + Duration::from_millis(900));
                        r#"{"foreground":{}}"#
                    }
                    other => panic!("unexpected call after expiry: {other:?}"),
                };
                Ok(Output {
                    status: successful_status(),
                    stdout: stdout.as_bytes().to_vec(),
                    stderr: Vec::new(),
                })
            }
        }

        let runner = ClockRunner {
            clock: &clock,
            recorded: RefCell::new(Vec::new()),
        };
        let live = LiveRex::with_runner("rex", runner);
        let worktrees = vec![wt("/repo/main", true)];
        let (statuses, preferred) =
            query_worktree_overlay_with_clock(&live, &worktrees, None, None, budget, &|| {
                clock.get()
            });
        assert_eq!(statuses, vec![None]);
        assert_eq!(preferred, None);

        let recorded = live.runner.recorded.borrow();
        assert_eq!(
            recorded.len(),
            3,
            "must stop after process exhausts budget: {recorded:?}"
        );
        assert_eq!(recorded[0].1, Some(Duration::from_millis(1500)));
        assert_eq!(recorded[1].1, Some(Duration::from_millis(1100)));
        assert_eq!(recorded[2].1, Some(Duration::from_millis(800)));
        // Neither `pwd` fallback nor `block:second` was queried after expiry.
        assert!(
            !recorded
                .iter()
                .any(|(c, _)| c.last().map(String::as_str) == Some("pwd"))
        );
        assert!(
            !recorded
                .iter()
                .any(|(c, _)| c.contains(&"block:second".to_string()))
        );
    }

    fn successful_status() -> std::process::ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(0)
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(0)
        }
    }

    #[test]
    fn real_rex_runner_prepends_autostart_false_and_configures_timeouts() {
        // 1. LiveRex::from_env uses 5s timeout; LiveRex::patient_from_env has no short timeout.
        assert_eq!(LiveRex::from_env().runner.timeout, Some(REX_TIMEOUT));
        assert_eq!(LiveRex::patient_from_env().runner.timeout, None);

        // 2. RealRexRunner always prepends `--autostart=false` ahead of caller args.
        let cmd = RealRexRunner::build_command(&OsString::from("rex"), &["zoom", "--on"]);
        let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                std::ffi::OsStr::new("--autostart=false"),
                std::ffi::OsStr::new("zoom"),
                std::ffi::OsStr::new("--on"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn real_rex_runner_executes_with_autostart_false_and_kills_stalled_child() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("hfv-rex-runner-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Live echo script proves `--autostart=false` is passed as arg 1 at runtime.
        let echo_bin = dir.join("fake-rex-echo");
        std::fs::write(&echo_bin, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        std::fs::set_permissions(&echo_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let live = LiveRex::with_runner(
            echo_bin.into_os_string(),
            RealRexRunner {
                timeout: Some(Duration::from_secs(5)),
            },
        );
        let out = live.run_json(&["zoom", "--on"]).unwrap();
        assert_eq!(out, "--autostart=false\nzoom\n--on\n");

        // 2. Stalled child (60s sleep) is killed and returns TimedOut well below 2s.
        let stall_bin = dir.join("fake-rex-stall");
        std::fs::write(&stall_bin, "#!/bin/sh\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&stall_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let live_stall = LiveRex::with_runner(
            stall_bin.into_os_string(),
            RealRexRunner {
                timeout: Some(Duration::from_millis(120)),
            },
        );
        let started = Instant::now();
        let err = live_stall
            .run_json(&["block", "ls", "--json"])
            .expect_err("stalled rex must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timed out too slowly: {:?}",
            started.elapsed()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
