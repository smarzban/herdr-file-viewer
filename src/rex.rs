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

/// Whether the process environment indicates it was launched inside a herdr-managed pane.
pub fn is_herdr_env(get: impl Fn(&str) -> Option<String>) -> bool {
    let non_empty = |k: &str| get(k).is_some_and(|v| !v.is_empty());
    get("HERDR_ENV").as_deref() == Some("1")
        || non_empty("HERDR_PANE_ID")
        || non_empty("HERDR_PLUGIN_CONTEXT_JSON")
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

    /// Run `rex --autostart=false <args…>` when only success/failure matters.
    fn run(&self, args: &[&str]) -> io::Result<()> {
        self.run_json(args).map(|_| ())
    }
}

/// Subprocess execution seam for [`LiveRex`], injected in tests so no real `rex` is needed.
pub trait RexRunner {
    fn run(&self, program: &OsString, args: &[&str]) -> io::Result<Output>;
}

/// Real subprocess runner: always prepends `--autostart=false`, runs in the launch dir, and
/// enforces an optional bounded timeout via [`crate::proc::wait_until`].
#[derive(Default)]
pub struct RealRexRunner {
    timeout: Option<Duration>,
}

impl RexRunner for RealRexRunner {
    fn run(&self, program: &OsString, args: &[&str]) -> io::Result<Output> {
        let started = Instant::now();
        let mut command = Command::new(program);
        crate::proc::in_launch_dir(&mut command)
            .arg("--autostart=false")
            .args(args);
        let captured = crate::proc::capture(&mut command, u64::MAX, &|| {
            self.timeout
                .is_some_and(|timeout| started.elapsed() >= timeout)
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

impl<R: RexRunner> RexCli for LiveRex<R> {
    fn run_json(&self, args: &[&str]) -> io::Result<String> {
        let out = self.runner.run(&self.program, args)?;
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

/// Resolve the `rex` CLI binary path from the live environment.
///
/// Order: `$REX_BIN` (if non-empty and exists) → `rex` on `$PATH` (if executable found) →
/// macOS `Rex.app` bundled CLI → bare `"rex"`.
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
    if let Some(p) = rex_bin_env.filter(|s| !s.is_empty())
        && exists(Path::new(&p))
    {
        return OsString::from(p);
    }
    if let Some(path_var) = path_env {
        let exe_name = if cfg!(windows) { "rex.exe" } else { "rex" };
        for dir in std::env::split_paths(&path_var) {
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
pub fn parse_program_status(json: &str) -> Option<String> {
    let parsed: RexProgramStatus = serde_json::from_str(json).ok()?;
    parsed
        .records
        .into_iter()
        .filter_map(|r| r.state)
        .filter(|s| !s.is_empty())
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
    let path_str = if let Some(rest) = raw.strip_prefix("file://") {
        // Strip host component up to the first `/`.
        let after_host = rest.find('/').map(|i| &rest[i..]).unwrap_or(rest);
        percent_decode(after_host)
    } else {
        raw
    };
    (!path_str.is_empty()).then(|| PathBuf::from(path_str))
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
/// `worktrees`. Bounded by [`OVERLAY_TOTAL_BUDGET`] and [`MAX_OVERLAY_BLOCKS`] so `W` stays
/// responsive even in large sessions. Degrades cleanly on any Rex error.
pub fn query_worktree_overlay(
    rex: &dyn RexCli,
    worktrees: &[Worktree],
    session_id: Option<&str>,
    our_block_id: Option<&str>,
) -> (Vec<Option<String>>, Option<PathBuf>) {
    let deadline = Instant::now() + OVERLAY_TOTAL_BUDGET;
    let mut ls_args: Vec<&str> = vec!["block", "ls", "--json"];
    if let Some(sid) = session_id.filter(|s| !s.is_empty() && crate::launch::is_flag_safe(s)) {
        ls_args.extend(["-s", sid]);
    }
    let Ok(blocks_json) = rex.run_json(&ls_args) else {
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
        if Instant::now() >= deadline {
            break;
        }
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
            .run_json(&status_args)
            .ok()
            .and_then(|s| parse_program_status(&s))
        else {
            continue;
        };

        if Instant::now() >= deadline {
            break;
        }
        let mut proc_args: Vec<&str> = vec!["block", "call", "-b", &bid];
        if let Some(sid) = session_id.filter(|s| !s.is_empty() && crate::launch::is_flag_safe(s)) {
            proc_args.extend(["-s", sid]);
        }
        proc_args.push("process");
        let cwd = rex
            .run_json(&proc_args)
            .ok()
            .and_then(|s| parse_process_cwd(&s))
            .or_else(|| {
                let mut pwd_args: Vec<&str> = vec!["block", "call", "-b", &bid];
                if let Some(sid) =
                    session_id.filter(|s| !s.is_empty() && crate::launch::is_flag_safe(s))
                {
                    pwd_args.extend(["-s", sid]);
                }
                pwd_args.push("pwd");
                rex.run_json(&pwd_args).ok().and_then(|s| parse_pwd_cwd(&s))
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
            detect_host(|k| (k == "HERDR_ENV").then(|| "0".into())),
            DetectedHost::Standalone
        );
    }

    #[test]
    fn resolve_program_prefers_rex_bin_then_path_then_default() {
        assert_eq!(
            resolve_program(
                Some("/custom/rex".into()),
                Some(OsString::from("/usr/bin")),
                |p| p == Path::new("/custom/rex")
            ),
            OsString::from("/custom/rex")
        );
        let expected_path = if cfg!(windows) {
            PathBuf::from("/fake/bin/rex.exe")
        } else {
            PathBuf::from("/fake/bin/rex")
        };
        assert_eq!(
            resolve_program(None, Some(OsString::from("/fake/bin")), |p| p
                == expected_path),
            expected_path.into_os_string()
        );
        assert_eq!(
            resolve_program(None, None, |_| false),
            OsString::from("rex")
        );
    }

    #[test]
    fn parse_program_status_picks_highest_priority_record() {
        let json = r#"{"records":[{"state":"idle"},{"state":"working"},{"state":"done"}]}"#;
        assert_eq!(parse_program_status(json), Some("working".into()));
        assert_eq!(parse_program_status(r#"{"records":[]}"#), None);
        assert_eq!(parse_program_status("not json"), None);
    }

    #[test]
    fn parse_pwd_decodes_file_urls_and_percent_escapes() {
        assert_eq!(
            parse_pwd_cwd(r#"{"pwd":"file://mac.local/Users/saeed/My%20Repo"}"#),
            Some(PathBuf::from("/Users/saeed/My Repo"))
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
        calls: RefCell<Vec<Vec<String>>>,
    }

    impl RexCli for StubRex {
        fn run_json(&self, args: &[&str]) -> io::Result<String> {
            let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let key = owned.join(" ");
            self.calls.borrow_mut().push(owned);
            self.replies
                .get(&key)
                .cloned()
                .ok_or_else(|| io::Error::other(format!("unexpected call: {key}")))
        }
    }

    #[test]
    fn query_worktree_overlay_skips_own_block_and_plain_shells() {
        let mut replies = HashMap::new();
        replies.insert(
            "block ls --json -s session:s1".into(),
            r#"{"blocks":[
                {"block_id":"block:self","flavor":"com.superlogical.terminal.shell","placement":"placed"},
                {"block_id":"block:plain","flavor":"com.superlogical.terminal.shell","placement":"placed"},
                {"block_id":"block:agent","flavor":"com.superlogical.terminal.shell","placement":"placed"}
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
        let stub = StubRex {
            replies,
            calls: RefCell::new(Vec::new()),
        };
        let worktrees = vec![wt("/repo/main", true), wt("/repo/wt-a", false)];
        let (statuses, preferred) =
            query_worktree_overlay(&stub, &worktrees, Some("session:s1"), Some("block:self"));
        assert_eq!(statuses, vec![None, Some("blocked".into())]);
        assert_eq!(preferred, Some(PathBuf::from("/repo/wt-a")));
        // Plain shell without program_status must not trigger a `process` call.
        assert!(
            !stub
                .calls
                .borrow()
                .iter()
                .any(|c| c.contains(&"block:plain".to_string())
                    && c.contains(&"process".to_string()))
        );
    }
}
