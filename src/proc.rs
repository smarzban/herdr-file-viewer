//! Shared subprocess reaping helpers.
//!
//! [`wait_until`] waits for a child through an absolute deadline; [`terminate_and_reap`]
//! kills and reaps on overrun. Used by the content renderer (`render.rs`) and the update
//! gateway (`update/gateway.rs`) so the timeout-kill semantics are defined once. [`capture`]
//! collects a child's output while staying ready to give up on it, for git (`git.rs`) and the herdr
//! CLI (`herdr.rs`).

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// The directory the viewer was launched from — herdr starts the pane in the plugin root —
/// recorded before the process cwd starts following the tree root (`app::follow_root`).
static LAUNCH_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Record the current directory as the launch directory. Call once, before the first `chdir`.
/// Later calls are ignored, so the first (pre-chdir) directory sticks.
pub fn remember_launch_dir() {
    if let Ok(dir) = std::env::current_dir() {
        let _ = LAUNCH_DIR.set(dir);
    }
}

/// Whether [`remember_launch_dir`] succeeded in capturing a launch directory.
///
/// `app::follow_root` checks this before moving the process cwd to the viewed repository: if the
/// initial working directory could not be read (e.g. it was deleted before startup), refusing to
/// `chdir` into an untrusted repository prevents relative program paths and child processes from
/// falling back to that repository.
pub(crate) fn has_launch_dir() -> bool {
    LAUNCH_DIR.get().is_some()
}

/// Run `cmd` from the launch directory rather than the viewer's live cwd.
///
/// The viewer's cwd follows the tree root, which may be an untrusted repository. External tools
/// (renderers, the editor, the OS opener, herdr) must not inherit it: a relative configured
/// program (`./tools/render`) would resolve inside that repository, and a tool that reads
/// cwd-local config (delta reads the enclosing repo's `.git/config`) would let the repository
/// steer it. Running them from the launch directory keeps the behaviour from before the cwd
/// followed the root. A no-op until [`remember_launch_dir`] runs (tests, other entry points).
pub fn in_launch_dir(cmd: &mut Command) -> &mut Command {
    if let Some(dir) = LAUNCH_DIR.get() {
        cmd.current_dir(dir);
    }
    cmd
}

/// Build a [`Command`] for an external program that is isolated from the viewer's live cwd.
///
/// Setting `cmd.current_dir(launch_dir)` alone does not fully isolate program lookup after
/// `app::follow_root` moves the process cwd to an untrusted repository:
/// - On Windows (and platform-dependently on Unix), a relative configured program such as
///   `./tools/render` is resolved against the **parent** process's cwd before `CreateProcessW`
///   applies the child's `lpCurrentDirectory`.
/// - A bare program name (`glow`, `delta`, `bat`, `git`, `curl`, `herdr`, `rex`, …) resolved
///   through `PATH` would resolve any relative `PATH` entry (such as `.`) against the live cwd,
///   and letting a missing bare name fall back to Rust's default Windows `search_paths` would
///   still consult parent `PATH` and `current_exe()`'s directory.
///
/// This builder resolves `program` up front via [`resolve_program`] and pins the child's working
/// directory to the launch directory via [`in_launch_dir`]. Callers that need a stricter working
/// directory (such as a fresh empty private temp directory) can override `.current_dir(...)`
/// afterwards.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(resolve_program(program.as_ref()));
    in_launch_dir(&mut cmd);
    cmd
}

/// Resolve `program` so spawning it can never execute a binary planted in the viewer's live cwd.
///
/// - Absolute paths are returned unchanged.
/// - Relative paths with a directory or drive component (`./tools/render`, `bin/bat`, `\foo`,
///   `C:foo`) are anchored to the recorded launch directory when known (failing closed on Windows
///   cross-drive relative paths that cannot be anchored to the launch drive).
/// - Bare names are resolved against **absolute** `PATH` entries only (plus
///   `%SystemRoot%\System32` and `%SystemRoot%` on Windows). Relative or empty `PATH` entries
///   (such as `.`) are skipped. If no executable exists in any trusted directory, returns a
///   non-existent absolute path so `Command::spawn` fails with `ErrorKind::NotFound` without
///   re-entering OS/stdlib search.
pub fn resolve_program(program: &OsStr) -> OsString {
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let system_root = system_root_dir();
    resolve_program_in(
        program,
        LAUNCH_DIR.get().map(PathBuf::as_path),
        &path_dirs,
        system_root.as_deref(),
        cfg!(windows),
        is_executable_file,
    )
}

fn system_root_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("SystemRoot")
            .filter(|r| !r.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Pure core of [`resolve_program`], parameterized over target OS semantics and filesystem checks
/// so Windows and Unix resolution rules are unit-testable on any host.
fn resolve_program_in(
    program: &OsStr,
    launch_dir: Option<&Path>,
    path_dirs: &[PathBuf],
    system_root: Option<&Path>,
    windows: bool,
    is_executable: impl Fn(&Path) -> bool,
) -> OsString {
    if program.is_empty() || is_absolute_program_path(program, windows) {
        return program.to_os_string();
    }

    if !is_bare_program_name(program, windows) {
        return match launch_dir {
            Some(dir) => anchor_relative_program(program, dir, system_root, windows),
            None => program.to_os_string(),
        };
    }

    let candidate_name: OsString = if windows && !program.as_encoded_bytes().contains(&b'.') {
        let mut with_exe = program.to_os_string();
        with_exe.push(".exe");
        with_exe
    } else {
        program.to_os_string()
    };

    for dir in path_dirs {
        if !is_absolute_program_path(dir.as_os_str(), windows) {
            continue;
        }
        let candidate = join_dir_and_name(dir, &candidate_name, windows);
        if is_executable(&candidate) {
            return candidate.into_os_string();
        }
    }

    if windows
        && let Some(sr) = system_root
        && is_absolute_program_path(sr.as_os_str(), true)
    {
        for dir in [
            join_dir_and_name(sr, OsStr::new("System32"), true),
            sr.to_path_buf(),
        ] {
            let candidate = join_dir_and_name(&dir, &candidate_name, true);
            if is_executable(&candidate) {
                return candidate.into_os_string();
            }
        }
    }

    missing_program_path(&candidate_name, system_root, windows)
}

/// Whether `program` is an absolute path under `windows` or Unix path rules.
pub(crate) fn is_absolute_program_path(program: &OsStr, windows: bool) -> bool {
    let bytes = program.as_encoded_bytes();
    if windows {
        let drive = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/');
        let unc = bytes.len() >= 2
            && matches!(bytes[0], b'\\' | b'/')
            && matches!(bytes[1], b'\\' | b'/');
        drive || unc
    } else {
        bytes.starts_with(b"/")
    }
}

/// Whether `program` is a bare executable name (no path separators, no Windows drive prefix,
/// not `.` or `..`).
fn is_bare_program_name(program: &OsStr, windows: bool) -> bool {
    let bytes = program.as_encoded_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." {
        return false;
    }
    if windows {
        !bytes.iter().any(|&b| matches!(b, b'/' | b'\\' | b':'))
    } else {
        !bytes.contains(&b'/')
    }
}

/// Anchor a non-absolute, non-bare program path against `launch_dir`.
fn anchor_relative_program(
    program: &OsStr,
    launch_dir: &Path,
    system_root: Option<&Path>,
    windows: bool,
) -> OsString {
    if !windows {
        return join_dir_and_name(launch_dir, program, false).into_os_string();
    }

    let bytes = program.as_encoded_bytes();
    // Root-relative (`\foo` or `/foo`, not `\\` / `//` / `\/` / `/\` which were classified as
    // absolute above). Reject a tail containing `:` (e.g. `\D:foo.exe`) or leading separator so
    // the result can never form a secondary drive prefix or escape `root`.
    if matches!(bytes.first(), Some(b'\\' | b'/')) {
        let Some(root) = windows_volume_root(launch_dir) else {
            return missing_program_path(OsStr::new("relative-program"), system_root, true);
        };
        let Some(tail) = strip_leading_ascii_bytes(program, 1) else {
            return missing_program_path(OsStr::new("relative-program"), system_root, true);
        };
        let tail_bytes = tail.as_encoded_bytes();
        if tail_bytes.is_empty()
            || matches!(tail_bytes.first(), Some(b'\\' | b'/'))
            || tail_bytes.contains(&b':')
        {
            return missing_program_path(OsStr::new("relative-program"), system_root, true);
        }
        return join_dir_and_name(Path::new(&root), &tail, true).into_os_string();
    }

    // Drive-relative (`C:foo` without `\` or `/` after `:`).
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let prog_drive = bytes[0];
        let same_drive = windows_drive_letter(launch_dir.as_os_str())
            .is_some_and(|d| d.eq_ignore_ascii_case(&prog_drive));
        if same_drive
            && let Some(tail) = strip_leading_ascii_bytes(program, 2)
            && !tail.is_empty()
            && !matches!(tail.as_encoded_bytes().first(), Some(b'\\' | b'/'))
            && !tail.as_encoded_bytes().contains(&b':')
        {
            return join_dir_and_name(launch_dir, &tail, true).into_os_string();
        }
        return missing_program_path(OsStr::new("drive-relative-program"), system_root, true);
    }

    // Reject any remaining colon-bearing Windows relative path (e.g. malformed drive prefix or
    // alternate data stream) rather than passing it through.
    if bytes.contains(&b':') {
        return missing_program_path(OsStr::new("relative-program"), system_root, true);
    }

    join_dir_and_name(launch_dir, program, true).into_os_string()
}

fn windows_drive_letter(path: &OsStr) -> Option<u8> {
    let bytes = path.as_encoded_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return Some(bytes[0]);
    }
    if bytes.len() >= 7
        && (bytes.starts_with(br"\\?\") || bytes.starts_with(br"\\.\"))
        && bytes[4].is_ascii_alphabetic()
        && bytes[5] == b':'
        && bytes[6] == b'\\'
    {
        return Some(bytes[4]);
    }
    None
}

fn windows_volume_root(dir: &Path) -> Option<OsString> {
    let bytes = dir.as_os_str().as_encoded_bytes();
    if bytes.len() >= 4 && (bytes.starts_with(br"\\?\") || bytes.starts_with(br"\\.\")) {
        let prefix = if bytes[2] == b'?' { r"\\?\" } else { r"\\.\" };
        if bytes.len() >= 7
            && bytes[4].is_ascii_alphabetic()
            && bytes[5] == b':'
            && bytes[6] == b'\\'
        {
            return Some(OsString::from(format!("{prefix}{}:\\", bytes[4] as char)));
        }
        // Verbatim/device UNC root (`\\?\UNC\server\share\...` or `\\.\UNC\server\share\...`).
        if bytes.len() >= 8
            && bytes[4..7].eq_ignore_ascii_case(b"UNC")
            && bytes[7] == b'\\'
            && let Some(text) = dir.to_str()
        {
            let mut parts = text[8..].split(['\\', '/']).filter(|s| !s.is_empty());
            let server = parts.next()?;
            let share = parts.next()?;
            return Some(OsString::from(format!("{prefix}UNC\\{server}\\{share}\\")));
        }
        // Unrecognized device namespace (e.g. `\\?\Volume{...}\`): fail closed.
        return None;
    }
    if let Some(drive) = windows_drive_letter(dir.as_os_str()) {
        return Some(OsString::from(format!("{}:\\", drive as char)));
    }
    if let Some(text) = dir.to_str()
        && bytes.len() >= 2
        && matches!(bytes[0], b'\\' | b'/')
        && matches!(bytes[1], b'\\' | b'/')
    {
        let mut parts = text[2..].split(['\\', '/']).filter(|s| !s.is_empty());
        let server = parts.next()?;
        let share = parts.next()?;
        return Some(OsString::from(format!(r"\\{server}\{share}\")));
    }
    None
}

fn strip_leading_ascii_bytes(s: &OsStr, n: usize) -> Option<OsString> {
    if let Some(text) = s.to_str() {
        return text.get(n..).map(OsString::from);
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = s.encode_wide().collect();
        return wide.get(n..).map(OsString::from_wide);
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Append `name` directly under `dir` using separator-aware concatenation rather than `Path::join`.
///
/// `Path::join` on Windows silently discards `dir` whenever `name` begins with a separator or
/// drive prefix, which would break anchoring and make Unix unit tests diverge from real Windows
/// behavior. Concatenating explicitly guarantees `dir` is always preserved identically on every
/// host.
fn join_dir_and_name(dir: &Path, name: &OsStr, windows: bool) -> PathBuf {
    let mut out = dir.as_os_str().to_os_string();
    let bytes = out.as_encoded_bytes();
    let ends_with_sep = if windows {
        bytes.last().is_some_and(|&b| matches!(b, b'\\' | b'/'))
    } else {
        bytes.last() == Some(&b'/')
    };
    if !bytes.is_empty() && !ends_with_sep {
        out.push(if windows { "\\" } else { "/" });
    }
    out.push(name);
    PathBuf::from(out)
}

/// Guaranteed-non-existent absolute path used when a bare program name is absent from every
/// trusted directory. Returning an absolute path prevents `Command::spawn` from falling back to
/// OS/stdlib search (which could consult relative `PATH` entries or `current_exe()`'s directory)
/// while still failing with `io::ErrorKind::NotFound`.
fn missing_program_path(name: &OsStr, system_root: Option<&Path>, windows: bool) -> OsString {
    const MISSING_SENTINEL: &str = ".file-viewer-missing-program";
    if windows {
        let base = match system_root {
            Some(sr) if is_absolute_program_path(sr.as_os_str(), true) => {
                join_dir_and_name(sr, OsStr::new("System32"), true)
            }
            _ => PathBuf::from(r"C:\"),
        };
        let sentinel_dir = join_dir_and_name(&base, OsStr::new(MISSING_SENTINEL), true);
        join_dir_and_name(&sentinel_dir, name, true).into_os_string()
    } else {
        Path::new("/")
            .join(MISSING_SENTINEL)
            .join(name)
            .into_os_string()
    }
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

#[cfg(windows)]
fn is_executable_file(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file(),
        // Windows App Execution Aliases (e.g. %LOCALAPPDATA%\Microsoft\WindowsApps\*.exe) are
        // IO_REPARSE_TAG_APPEXECLINK reparse points whose target metadata lookup fails with
        // ERROR_CANT_ACCESS_FILE (1920), while symlink_metadata sees the non-directory alias.
        Err(err) if err.raw_os_error() == Some(1920) => {
            std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_dir())
        }
        Err(_) => false,
    }
}

const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// The interval for the first [`EAGER_POLLING`] of a wait. Most waits start as the child's output
/// ends, when it is within a millisecond or so of being reapable; sleeping a full
/// [`POLL_INTERVAL`] there costs more than the command did.
const EAGER_POLL_INTERVAL: Duration = Duration::from_millis(1);
const EAGER_POLLING: Duration = Duration::from_millis(50);

/// Wait for `child` through its caller's absolute deadline.
///
/// The deadline bounds only the wait for useful work: on overrun (or a wait error) the child is
/// killed and reaped **unconditionally**, so the call may briefly outlive the deadline. That is
/// deliberate — see [`terminate_and_reap`] — and must not be "fixed" by bounding the reap, which
/// reintroduces zombie leaks under load. A normally exited child returns its full exit status; an
/// overrun returns `None` after the kill and reap.
pub fn wait_until(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => sleep_before_next_poll(started, deadline),
            Ok(None) | Err(_) => {
                let _ = terminate_and_reap(child);
                return None;
            }
        }
    }
}

/// Kill and reap `child` unconditionally, returning its exit status when the OS reports one.
///
/// SIGKILL cannot be ignored, so the post-kill `wait()` returns promptly except in pathological
/// OS stalls (e.g. uninterruptible sleep), where nothing shorter of leaking the child would help.
/// Accepting that brief overrun is what guarantees no zombie or leaked pipe survives a caller's
/// deadline — a deadline-bounded reap returns early under load and leaks the killed child instead.
pub fn terminate_and_reap(child: &mut Child) -> Option<ExitStatus> {
    if let Ok(Some(status)) = child.try_wait() {
        return Some(status);
    }
    let _ = child.kill();
    child.wait().ok()
}

/// What [`capture`] collected from a child that ran to its end.
#[derive(Debug)]
pub struct Captured {
    pub stdout: Vec<u8>,
    /// How the child exited, when the OS says. Not the child's own answer if the output reached the
    /// cap, because the child is killed there.
    pub status: Option<ExitStatus>,
}

impl Captured {
    pub fn success(&self) -> bool {
        self.status.is_some_and(|status| status.success())
    }
}

/// Why [`capture`] has no output to return.
#[derive(Debug, PartialEq, Eq)]
pub enum CaptureError {
    /// The child could not be started.
    NotStarted,
    /// `give_up` said to stop. The child is killed and reaped.
    GaveUp,
}

/// How long a child may stay after closing its stdout before [`capture`] kills it. All it had to say
/// has been said, so what is lost is its exit status, and callers read a killed child as a failure.
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// How long [`capture`] keeps reading after the child has exited. A process the child left behind can
/// hold the pipe open for as long as it likes, and by then the pipe holds only the last few kilobytes
/// of the child's own output, which the reader takes in one go.
const LEFTOVER_GRACE: Duration = Duration::from_secs(1);

/// Run `cmd` and collect up to `cap` bytes of its stdout, until the child has exited.
///
/// `give_up` says whether the answer has stopped being wanted. It is asked before the child is
/// started, every [`POLL_INTERVAL`] while it runs, and once more when it is done, so a caller that
/// moved on never gets an answer. Once it has said yes it must keep saying so.
pub fn capture(
    cmd: &mut Command,
    cap: u64,
    give_up: &dyn Fn() -> bool,
) -> Result<Captured, CaptureError> {
    if give_up() {
        return Err(CaptureError::GaveUp);
    }
    let captured = run_to_the_end(cmd, cap, give_up)?;
    if give_up() {
        return Err(CaptureError::GaveUp);
    }
    Ok(captured)
}

/// [`capture`] between its first and last question.
///
/// The output is read on its own thread, because a read blocks for as long as the child is silent.
/// That thread is never joined: it ends when the last holder of the pipe does.
fn run_to_the_end(
    cmd: &mut Command,
    cap: u64,
    give_up: &dyn Fn() -> bool,
) -> Result<Captured, CaptureError> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| CaptureError::NotStarted)?;
    let output = SharedOutput::default();
    let (done, all_read) = mpsc::channel::<()>();
    if let Some(stdout) = child.stdout.take() {
        let mut output = output.clone();
        let reader = std::thread::Builder::new().spawn(move || {
            let _ = std::io::copy(&mut stdout.take(cap), &mut output);
            drop(done);
        });
        if reader.is_err() {
            let _ = terminate_and_reap(&mut child);
            return Err(CaptureError::NotStarted);
        }
    }
    let mut exited: Option<Instant> = None;
    // Nothing is ever sent: the channel closes when the reader is done.
    while let Err(mpsc::RecvTimeoutError::Timeout) = all_read.recv_timeout(POLL_INTERVAL) {
        if give_up() {
            let _ = terminate_and_reap(&mut child);
            return Err(CaptureError::GaveUp);
        }
        let status = match child.try_wait() {
            Ok(None) => continue,
            Ok(status) => status,
            Err(_) => None,
        };
        if exited.get_or_insert_with(Instant::now).elapsed() >= LEFTOVER_GRACE {
            return Ok(Captured {
                stdout: output.take(),
                status,
            });
        }
    }
    let stdout = output.take();
    if stdout.len() as u64 >= cap {
        // Nobody reads the rest, so the child may be blocked writing it.
        let status = terminate_and_reap(&mut child);
        return Ok(Captured { stdout, status });
    }
    let status = wait_for_exit(&mut child, give_up, EXIT_GRACE)?;
    Ok(Captured { stdout, status })
}

/// Wait for a child that has closed its output. That normally means that it is exiting, but it can
/// also stay: it is killed once `give_up` says so or `grace` is over.
fn wait_for_exit(
    child: &mut Child,
    give_up: &dyn Fn() -> bool,
    grace: Duration,
) -> Result<Option<ExitStatus>, CaptureError> {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) if give_up() => {
                let _ = terminate_and_reap(child);
                return Err(CaptureError::GaveUp);
            }
            Ok(None) if started.elapsed() < grace => {
                sleep_before_next_poll(started, started + grace);
            }
            Ok(None) => return Ok(terminate_and_reap(child)),
            Err(_) => {
                let _ = terminate_and_reap(child);
                return Ok(None);
            }
        }
    }
}

/// What the reader thread of [`run_to_the_end`] has read so far, so that a pipe that never closes
/// does not keep it from the caller.
#[derive(Clone, Default)]
struct SharedOutput(Arc<Mutex<Vec<u8>>>);

impl SharedOutput {
    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl Write for SharedOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn sleep_before_next_poll(started: Instant, deadline: Instant) {
    let interval = if started.elapsed() < EAGER_POLLING {
        EAGER_POLL_INTERVAL
    } else {
        POLL_INTERVAL
    };
    std::thread::sleep(interval.min(deadline.saturating_duration_since(Instant::now())));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const STALL_FIXTURE_ENV: &str = "HERDR_FV_PROC_STALL_FIXTURE";
    const STALL_FIXTURE_NAME: &str = "proc::tests::wait_until_stalled_child_fixture";
    const STALL_FIXTURE_MARKER: &str = "herdr-fv-proc-stall";

    #[test]
    fn resolve_program_keeps_absolute_paths_unchanged() {
        assert_eq!(
            resolve_program_in(
                OsStr::new("/usr/local/bin/glow"),
                Some(Path::new("/plugin")),
                &[],
                None,
                false,
                |_| false,
            ),
            OsString::from("/usr/local/bin/glow")
        );
        for win_abs in [
            r"C:\tools\glow.exe",
            "C:/tools/glow",
            r"\\server\share\glow.exe",
            "//server/share/glow.exe",
            r"\/server/share/glow.exe",
            r"/\server\share\glow.exe",
            r"\\?\C:\tools\glow.exe",
            r"\\?\UNC\server\share\glow.exe",
        ] {
            assert_eq!(
                resolve_program_in(
                    OsStr::new(win_abs),
                    Some(Path::new(r"C:\plugin")),
                    &[],
                    Some(Path::new(r"C:\Windows")),
                    true,
                    |_| false,
                ),
                OsString::from(win_abs),
                "absolute Windows path must pass through unchanged: {win_abs}"
            );
        }
    }

    #[test]
    fn resolve_program_bare_name_skips_relative_path_entries_on_unix_and_windows() {
        let unix_dirs = vec![
            PathBuf::from("."),
            PathBuf::from(""),
            PathBuf::from("bin"),
            PathBuf::from("/usr/bin"),
        ];
        assert_eq!(
            resolve_program_in(
                OsStr::new("glow"),
                Some(Path::new("/plugin")),
                &unix_dirs,
                None,
                false,
                |p| p == Path::new("./glow")
                    || p == Path::new("bin/glow")
                    || p == Path::new("/usr/bin/glow"),
            ),
            OsString::from("/usr/bin/glow")
        );

        let win_dirs = vec![
            PathBuf::from("."),
            PathBuf::from(""),
            PathBuf::from("bin"),
            PathBuf::from(r".\tools"),
            PathBuf::from(r"\root-rel"),
            PathBuf::from("C:drive-rel"),
            PathBuf::from(r"C:\Tools"),
        ];
        assert_eq!(
            resolve_program_in(
                OsStr::new("glow"),
                Some(Path::new(r"C:\plugin")),
                &win_dirs,
                Some(Path::new(r"C:\Windows")),
                true,
                |p| p == Path::new(r".\glow.exe")
                    || p == Path::new(r"bin\glow.exe")
                    || p == Path::new(r"C:\Tools\glow.exe"),
            ),
            OsString::from(r"C:\Tools\glow.exe")
        );

        // Explicit extension (e.g. `.cmd` or `.exe`) is preserved without double-appending `.exe`.
        assert_eq!(
            resolve_program_in(
                OsStr::new("code.cmd"),
                Some(Path::new(r"C:\plugin")),
                &win_dirs,
                Some(Path::new(r"C:\Windows")),
                true,
                |p| p == Path::new(r"C:\Tools\code.cmd"),
            ),
            OsString::from(r"C:\Tools\code.cmd")
        );
    }

    #[test]
    fn resolve_program_windows_falls_back_to_system_root() {
        assert_eq!(
            resolve_program_in(
                OsStr::new("curl"),
                Some(Path::new(r"C:\plugin")),
                &[],
                Some(Path::new(r"C:\Windows")),
                true,
                |p| p == Path::new(r"C:\Windows\System32\curl.exe"),
            ),
            OsString::from(r"C:\Windows\System32\curl.exe")
        );
        assert_eq!(
            resolve_program_in(
                OsStr::new("explorer"),
                Some(Path::new(r"C:\plugin")),
                &[],
                Some(Path::new(r"C:\Windows")),
                true,
                |p| p == Path::new(r"C:\Windows\explorer.exe"),
            ),
            OsString::from(r"C:\Windows\explorer.exe")
        );
    }

    #[test]
    fn resolve_program_missing_bare_name_fails_closed_to_absolute_sentinel() {
        let unix_missing = resolve_program_in(
            OsStr::new("glow"),
            Some(Path::new("/plugin")),
            &[PathBuf::from("."), PathBuf::from("/usr/bin")],
            None,
            false,
            |_| false,
        );
        assert!(
            is_absolute_program_path(&unix_missing, false),
            "missing Unix bare name must become an absolute sentinel: {unix_missing:?}"
        );

        let win_missing = resolve_program_in(
            OsStr::new("glow"),
            Some(Path::new(r"C:\plugin")),
            &[PathBuf::from("."), PathBuf::from(r"C:\Tools")],
            Some(Path::new(r"C:\Windows")),
            true,
            |_| false,
        );
        assert_eq!(
            win_missing,
            OsString::from(r"C:\Windows\System32\.file-viewer-missing-program\glow.exe")
        );

        let win_missing_no_sysroot = resolve_program_in(
            OsStr::new("glow"),
            Some(Path::new(r"C:\plugin")),
            &[],
            None,
            true,
            |_| false,
        );
        assert_eq!(
            win_missing_no_sysroot,
            OsString::from(r"C:\.file-viewer-missing-program\glow.exe")
        );

        // Live spawn of an absent bare program fails with ErrorKind::NotFound so callers like
        // `render.rs` still classify missing renderers accurately.
        let err = command("file-viewer-definitely-absent-program-xyz")
            .spawn()
            .expect_err("absent bare program must fail to spawn");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn resolve_program_anchors_relative_paths_to_launch_dir() {
        assert_eq!(
            resolve_program_in(
                OsStr::new("./tools/render"),
                Some(Path::new("/plugin")),
                &[],
                None,
                false,
                |_| false,
            ),
            OsString::from("/plugin/./tools/render")
        );
        assert_eq!(
            resolve_program_in(
                OsStr::new(".."),
                Some(Path::new("/plugin")),
                &[],
                None,
                false,
                |_| false,
            ),
            OsString::from("/plugin/..")
        );
        assert_eq!(
            resolve_program_in(
                OsStr::new(r".\tools\render.exe"),
                Some(Path::new(r"C:\plugin")),
                &[],
                Some(Path::new(r"C:\Windows")),
                true,
                |_| false,
            ),
            OsString::from(r"C:\plugin\.\tools\render.exe")
        );
        // Root-relative path resolves against the launch directory's drive or UNC share root.
        assert_eq!(
            resolve_program_in(
                OsStr::new(r"\tools\render.exe"),
                Some(Path::new(r"C:\plugin")),
                &[],
                Some(Path::new(r"C:\Windows")),
                true,
                |_| false,
            ),
            OsString::from(r"C:\tools\render.exe")
        );
        assert_eq!(
            resolve_program_in(
                OsStr::new(r"\tools\render.exe"),
                Some(Path::new(r"\\server\share\plugin")),
                &[],
                Some(Path::new(r"C:\Windows")),
                true,
                |_| false,
            ),
            OsString::from(r"\\server\share\tools\render.exe")
        );
        // Verbatim UNC launch_dir preserves `\\?\UNC\server\share\`, and unrecognized device
        // namespaces (`\\?\Volume{...}\`) fail closed rather than treating `?` as a server name.
        assert_eq!(
            resolve_program_in(
                OsStr::new(r"\tools\render.exe"),
                Some(Path::new(r"\\?\UNC\server\share\plugin")),
                &[],
                Some(Path::new(r"C:\Windows")),
                true,
                |_| false,
            ),
            OsString::from(r"\\?\UNC\server\share\tools\render.exe")
        );
        assert_eq!(
            resolve_program_in(
                OsStr::new(r"\tools\render.exe"),
                Some(Path::new(r"\\?\Volume{1234}\plugin")),
                &[],
                Some(Path::new(r"C:\Windows")),
                true,
                |_| false,
            ),
            OsString::from(r"C:\Windows\System32\.file-viewer-missing-program\relative-program")
        );
        // Compound secondary-drive prefixes and colon-bearing relative tails fail closed rather
        // than escaping anchoring to an unanchored drive-relative path.
        assert_eq!(
            resolve_program_in(
                OsStr::new(r"C:D:tools\render.exe"),
                Some(Path::new(r"C:\plugin")),
                &[],
                Some(Path::new(r"C:\Windows")),
                true,
                |_| false,
            ),
            OsString::from(
                r"C:\Windows\System32\.file-viewer-missing-program\drive-relative-program"
            )
        );
        assert_eq!(
            resolve_program_in(
                OsStr::new(r"\D:tools\render.exe"),
                Some(Path::new(r"C:\plugin")),
                &[],
                Some(Path::new(r"C:\Windows")),
                true,
                |_| false,
            ),
            OsString::from(r"C:\Windows\System32\.file-viewer-missing-program\relative-program")
        );
        assert_eq!(
            resolve_program_in(
                OsStr::new(r"tools:stream.exe"),
                Some(Path::new(r"C:\plugin")),
                &[],
                Some(Path::new(r"C:\Windows")),
                true,
                |_| false,
            ),
            OsString::from(r"C:\Windows\System32\.file-viewer-missing-program\relative-program")
        );
        // Same-drive drive-relative path anchors to launch_dir; cross-drive fails closed.
        assert_eq!(
            resolve_program_in(
                OsStr::new(r"c:tools\render.exe"),
                Some(Path::new(r"C:\plugin")),
                &[],
                Some(Path::new(r"C:\Windows")),
                true,
                |_| false,
            ),
            OsString::from(r"C:\plugin\tools\render.exe")
        );
        assert_eq!(
            resolve_program_in(
                OsStr::new(r"C:tools\render.exe"),
                Some(Path::new(r"\\?\C:\plugin")),
                &[],
                Some(Path::new(r"C:\Windows")),
                true,
                |_| false,
            ),
            OsString::from(r"\\?\C:\plugin\tools\render.exe")
        );
        let cross_drive = resolve_program_in(
            OsStr::new(r"D:tools\render.exe"),
            Some(Path::new(r"C:\plugin")),
            &[],
            Some(Path::new(r"C:\Windows")),
            true,
            |_| false,
        );
        assert_eq!(
            cross_drive,
            OsString::from(
                r"C:\Windows\System32\.file-viewer-missing-program\drive-relative-program"
            )
        );
        // Without a recorded launch dir (tests/CLI helpers), relative paths stay as given.
        assert_eq!(
            resolve_program_in(OsStr::new("./tools/render"), None, &[], None, false, |_| {
                false
            },),
            OsString::from("./tools/render")
        );
    }

    fn fixture_command(stall: bool) -> Command {
        let mut command = Command::new(std::env::current_exe().expect("test binary path"));
        command.args(["--exact", STALL_FIXTURE_NAME, "--", STALL_FIXTURE_MARKER]);
        if stall {
            command.env(STALL_FIXTURE_ENV, "1");
        } else {
            command.env_remove(STALL_FIXTURE_ENV);
        }
        command
    }

    #[test]
    fn wait_until_stalled_child_fixture() {
        if std::env::var_os(STALL_FIXTURE_ENV).is_some()
            && std::env::args().any(|argument| argument == STALL_FIXTURE_MARKER)
        {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    #[test]
    fn wait_until_returns_a_successful_normal_status() {
        let mut child = fixture_command(false)
            .spawn()
            .expect("fixture child starts");

        assert!(
            wait_until(&mut child, Instant::now() + Duration::from_secs(1))
                .is_some_and(|status| status.success()),
            "a normally completing renderer child retains its successful status"
        );
    }

    #[test]
    fn wait_until_times_out_and_reaps_a_stalled_child() {
        let mut child = fixture_command(true).spawn().expect("stalled child starts");
        let started = Instant::now();

        assert_eq!(
            wait_until(&mut child, Instant::now() + Duration::from_millis(100)),
            None
        );
        // Bounded vs unbounded: the fixture child stalls for 60s, so this proves termination and
        // reaping returned rather than waiting on it. 2s is 20x the requested timeout — ample for a
        // loaded runner (the flakes this replaced were 314-340ms) while still rejecting a
        // multi-second reap tail, which a 5s bound let through. Not `timeout + small slack` (100ms
        // asserted under 250ms): that is a coin flip. See AGENTS.md, "Tests prove things
        // deterministically".
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "termination and reaping must return rather than wait out the stalled child: {:?}",
            started.elapsed()
        );
        assert!(
            child.try_wait().unwrap().is_some(),
            "the killed renderer child is reaped"
        );
    }

    #[test]
    fn capture_returns_a_finished_childs_output_without_asking_to_give_up() {
        let captured = capture(&mut fixture_command(false), u64::MAX, &|| false)
            .expect("the fixture child runs");
        assert!(captured.success());
        assert!(
            String::from_utf8_lossy(&captured.stdout).contains("test result: ok"),
            "{captured:?}"
        );
        assert_eq!(
            capture(
                &mut Command::new("/no/such/program/herdr-fv"),
                u64::MAX,
                &|| false
            )
            .map(|_| ()),
            Err(CaptureError::NotStarted)
        );
    }

    #[test]
    fn capture_stops_reading_at_its_cap() {
        let captured =
            capture(&mut fixture_command(false), 5, &|| false).expect("the fixture child runs");
        assert_eq!(captured.stdout.len(), 5);
    }

    #[test]
    fn capture_gives_up_on_a_stalled_child_as_soon_as_it_is_told_to() {
        let asked = Cell::new(0);
        let started = Instant::now();
        let result = capture(&mut fixture_command(true), u64::MAX, &|| {
            asked.set(asked.get() + 1);
            asked.get() == 3
        });
        assert_eq!(result.map(|_| ()), Err(CaptureError::GaveUp));
        assert_eq!(asked.get(), 3, "it stops at the first yes");
        assert_did_not_wait_out_the_child(started);
    }

    /// An answer nobody waits for is not started, and one that comes in as the caller moves on is not
    /// returned: the caller would go on to the next step with it.
    #[test]
    fn capture_returns_nothing_to_a_caller_that_has_moved_on() {
        let unwanted = capture(
            &mut Command::new("/no/such/program/herdr-fv"),
            u64::MAX,
            &|| true,
        );
        assert_eq!(
            unwanted.map(|_| ()),
            Err(CaptureError::GaveUp),
            "asked before the child is started"
        );

        let asked = Cell::new(0);
        let count = || asked.set(asked.get() + 1);
        capture(&mut fixture_command(false), u64::MAX, &|| {
            count();
            false
        })
        .expect("the fixture child runs");
        assert!(asked.get() >= 2, "asked again once the output is in");
    }

    /// Bounded vs unbounded, as in `wait_until_times_out_and_reaps_a_stalled_child`.
    fn assert_did_not_wait_out_the_child(started: Instant) {
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "giving up must not wait out the child: {:?}",
            started.elapsed()
        );
    }

    /// A child that has closed its output is not waited for past the moment its caller gives up, nor
    /// past the grace when the answer is still wanted. Either way it is gone afterwards.
    #[test]
    fn a_child_that_stays_after_its_output_is_ended() {
        assert_eq!(EXIT_GRACE, Duration::from_secs(5));
        for (given_up, grace) in [(true, EXIT_GRACE), (false, Duration::from_millis(100))] {
            let mut child = fixture_command(true).spawn().expect("stalled child starts");
            let started = Instant::now();
            let status = wait_for_exit(&mut child, &|| given_up, grace);
            assert_did_not_wait_out_the_child(started);
            if given_up {
                assert_eq!(status, Err(CaptureError::GaveUp));
            } else {
                assert!(status.unwrap().is_some_and(|status| !status.success()));
            }
            // Asked of the system first: `try_wait` would reap a child that was left behind.
            #[cfg(unix)]
            assert!(!with_a_shell::is_running(&child.id().to_string()));
            assert!(child.try_wait().unwrap().is_some(), "the child is reaped");
        }
    }

    #[cfg(unix)]
    mod with_a_shell {
        use super::*;
        use std::path::Path;

        fn shell(script: &str, argument: &Path) -> Command {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script, "sh"]).arg(argument);
            command
        }

        /// The process id a script wrote to `path`, once it has.
        fn pid_in(path: &Path) -> Option<String> {
            let pid = std::fs::read_to_string(path).ok()?;
            pid.ends_with('\n').then(|| pid.trim().to_string())
        }

        pub(super) fn is_running(pid: &str) -> bool {
            Command::new("/bin/kill")
                .args(["-0", pid])
                .stderr(Stdio::null())
                .status()
                .expect("kill runs")
                .success()
        }

        struct PidFile(PathBuf);
        impl PidFile {
            fn new(name: &str) -> Self {
                Self(std::env::temp_dir().join(format!("hfv-proc-{name}-{}", std::process::id())))
            }
        }
        impl Drop for PidFile {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        /// Giving up has to end the child, not only stop waiting for it.
        #[test]
        fn capture_leaves_no_child_behind_when_it_gives_up() {
            let file = PidFile::new("silent");
            let script = "echo $$ > \"$1\"; exec sleep 60";
            let started = Instant::now();
            let result = capture(&mut shell(script, &file.0), u64::MAX, &|| {
                pid_in(&file.0).is_some()
            });
            assert_eq!(result.map(|_| ()), Err(CaptureError::GaveUp));
            assert_did_not_wait_out_the_child(started);
            let pid = pid_in(&file.0).expect("the script wrote its process id");
            assert!(!is_running(&pid), "the child is still there");
        }

        /// A child can close its output and stay. Its answer is whole, but it has not said that it
        /// succeeded.
        #[test]
        fn capture_does_not_take_a_child_that_never_exits_for_a_success() {
            let captured = capture(
                &mut shell("echo said; exec >&-; exec sleep 60", Path::new("")),
                u64::MAX,
                &|| false,
            )
            .expect("the shell runs");
            assert_eq!(captured.stdout, b"said\n");
            assert!(!captured.success(), "{captured:?}");
        }

        /// A process the child leaves behind can hold the pipe for as long as it lives. The child's
        /// own answer is whole by then and must not wait for it, even for a caller that never gives
        /// up.
        #[test]
        fn capture_returns_the_answer_of_a_child_whose_pipe_outlives_it() {
            assert_eq!(LEFTOVER_GRACE, Duration::from_secs(1));
            let started = Instant::now();
            let captured = capture(
                &mut shell("sleep 60 & echo $!", Path::new("")),
                u64::MAX,
                &|| false,
            )
            .expect("the shell runs");
            let took = started.elapsed();
            let left_behind = String::from_utf8(captured.stdout.clone()).unwrap();
            let left_behind = left_behind.trim();
            assert!(is_running(left_behind), "the fixture holds the pipe");
            let _ = Command::new("/bin/kill").arg(left_behind).status();
            assert!(captured.success(), "{captured:?}");
            // The fixture holds the pipe for 60s, against a grace of one second.
            assert!(took < Duration::from_secs(20), "{took:?}");
        }
    }
}
