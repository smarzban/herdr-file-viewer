//! Host Adapter — herdr query seam (AC-3, AC-15).
//!
//! Provides the [`HerdrCli`] trait as the substitution point for all herdr JSON queries,
//! and [`LiveHerdr`] as the real implementation. Tests inject a fake [`CommandRunner`] so
//! nothing is ever really spawned (hermetic).
//!
//! **Read-only w.r.t. files and git:** this seam runs herdr *queries* ([`HerdrCli::run_json`])
//! plus, via [`HerdrCli::run`], the occasional host **layout** command (e.g. `pane zoom`). Neither
//! touches file or git state — the constitution's read-only invariant is about the filesystem and
//! the repo, and driving herdr's own layout through its documented CLI is "good plugin citizen".
//! The args are passed by callers; nothing in this module constructs a file/git mutation.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use crate::proc::CaptureError;

/// Run read-only herdr subcommands and return their JSON stdout.
///
/// Callers pass the subcommand args; this seam executes and returns the output.
/// On a non-zero exit the call returns `Err` so the caller can degrade (AC-15).
pub trait HerdrCli {
    /// Run a read-only herdr subcommand expected to emit JSON on stdout.
    fn run_json(&self, args: &[&str]) -> io::Result<String>;

    /// Run a herdr subcommand for its **side effect** — a host layout op such as
    /// `pane zoom --current --on` — discarding stdout. Still read-only with respect to files and
    /// git (herdr layout only). Defaults to [`run_json`], so existing implementations (and test
    /// fakes) get it for free; the default records/executes exactly the same way, it just drops
    /// the JSON. Callers treat it as best-effort and ignore the `Err`.
    fn run(&self, args: &[&str]) -> io::Result<()> {
        self.run_json(args).map(|_| ())
    }
}

/// The inner command-execution seam. The real implementation shells out via
/// [`std::process::Command`]; tests substitute a recorder.
pub trait CommandRunner {
    fn run(&self, program: &OsStr, args: &[&str]) -> io::Result<Output>;
}

/// How long a herdr command may take. They answer over a local socket in milliseconds, and they run
/// on the input thread, so a herdr that never answers must not freeze the viewer with it.
const HERDR_TIMEOUT: Duration = Duration::from_secs(5);

/// The real [`CommandRunner`]: delegates to [`std::process::Command`].
pub struct RealRunner;

impl CommandRunner for RealRunner {
    fn run(&self, program: &OsStr, args: &[&str]) -> io::Result<Output> {
        run_within(program, args, HERDR_TIMEOUT)
    }
}

/// Run `program`, killing it and failing with [`io::ErrorKind::TimedOut`] after `timeout`.
fn run_within(program: &OsStr, args: &[&str], timeout: Duration) -> io::Result<Output> {
    let deadline = Instant::now() + timeout;
    let mut command = Command::new(program);
    crate::proc::in_launch_dir(&mut command).args(args);
    let captured = crate::proc::capture(&mut command, u64::MAX, &|| Instant::now() >= deadline)
        .map_err(|error| match error {
            CaptureError::NotStarted => io::Error::other("herdr could not be started"),
            CaptureError::GaveUp => io::ErrorKind::TimedOut.into(),
        })?;
    Ok(Output {
        status: captured
            .status
            .ok_or_else(|| io::Error::other("herdr's exit status is unknown"))?,
        stdout: captured.stdout,
        stderr: Vec::new(),
    })
}

/// Resolves and invokes the herdr binary via an injected [`CommandRunner`].
///
/// Construct with [`LiveHerdr::from_env`] for production use, or
/// [`LiveHerdr::with_runner`] for tests.
pub struct LiveHerdr<R: CommandRunner = RealRunner> {
    program: OsString,
    runner: R,
}

impl LiveHerdr<RealRunner> {
    /// Resolve the herdr binary: `$HERDR_BIN_PATH` if set and non-empty,
    /// otherwise `"herdr"` (expected on `$PATH`).
    pub fn from_env() -> Self {
        let program = resolve_program(std::env::var("HERDR_BIN_PATH").ok());
        Self {
            program,
            runner: RealRunner,
        }
    }
}

impl<R: CommandRunner> LiveHerdr<R> {
    /// Construct with an explicit program name and runner (for tests).
    pub fn with_runner(program: impl Into<OsString>, runner: R) -> Self {
        Self {
            program: program.into(),
            runner,
        }
    }
}

impl<R: CommandRunner> HerdrCli for LiveHerdr<R> {
    fn run_json(&self, args: &[&str]) -> io::Result<String> {
        let out = self.runner.run(&self.program, args)?;
        if !out.status.success() {
            return Err(io::Error::other("herdr exited non-zero"));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// Resolve the herdr binary path from the optional env-var value.
///
/// - `Some(non-empty)` → use that path (with the Windows `.exe`-suffix seam below applied).
/// - `None` or `Some("")` → fall back to `"herdr"`.
pub fn resolve_program(var: Option<String>) -> OsString {
    resolve_program_with(var, Path::exists)
}

/// [`resolve_program`]'s logic, factored out so the Windows `.exe`-suffix seam is testable
/// from an injected exists-predicate (no real filesystem probing needed in tests).
fn resolve_program_with(var: Option<String>, exists: impl Fn(&Path) -> bool) -> OsString {
    match var {
        Some(v) if !v.is_empty() => with_exe_suffix(v, exists),
        _ => OsString::from("herdr"),
    }
}

/// unix: an explicit path/name is used exactly as configured (unchanged — AC-3).
#[cfg(not(windows))]
fn with_exe_suffix(v: String, _exists: impl Fn(&Path) -> bool) -> OsString {
    OsString::from(v)
}

/// Windows: a *bare* name (no path separator) defers to the OS's own `PATH`/`PATHEXT` search —
/// untouched, since the OS already tries `.exe`/`.cmd`/… there. An *explicit* path that lacks
/// an extension and is not found as given resolves to its `.exe` form, so a configured value
/// like `C:\tools\herdr` (commonly typed without the suffix) still locates the real binary
/// (AC-9).
#[cfg(windows)]
fn with_exe_suffix(v: String, exists: impl Fn(&Path) -> bool) -> OsString {
    let path = Path::new(&v);
    let is_explicit_path = v.contains('/') || v.contains('\\');
    if is_explicit_path && path.extension().is_none() && !exists(path) {
        return OsString::from(format!("{v}.exe"));
    }
    OsString::from(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- with_exe_suffix: Windows executable-suffix resolution (AC-9, T-6) -----

    /// unix: any explicit path/name is returned exactly as configured, regardless of what the
    /// (injected, never consulted) exists-predicate would say — AC-3.
    #[cfg(not(windows))]
    #[test]
    fn with_exe_suffix_unix_returns_the_value_unchanged() {
        let got = resolve_program_with(Some("/custom/herdr".to_string()), |_| false);
        assert_eq!(got, OsString::from("/custom/herdr"));
    }

    /// Windows: an explicit path lacking an extension and not found as given resolves to its
    /// `.exe` form.
    #[cfg(windows)]
    #[test]
    fn with_exe_suffix_windows_explicit_path_without_extension_gets_exe_suffix() {
        let got = resolve_program_with(Some(r"C:\tools\herdr".to_string()), |_| false);
        assert_eq!(got, OsString::from(r"C:\tools\herdr.exe"));
    }

    /// Windows: a bare name (no path separator) defers to the OS's own `PATH`/`PATHEXT`
    /// search — left untouched even though it "doesn't exist" by the injected predicate.
    #[cfg(windows)]
    #[test]
    fn with_exe_suffix_windows_bare_name_defers_to_path_search() {
        let got = resolve_program_with(Some("herdr".to_string()), |_| false);
        assert_eq!(got, OsString::from("herdr"));
    }

    /// Windows: an explicit path that already exists as given (e.g. a `.bat` shim, or any
    /// extension-less file that really is the binary) is left untouched.
    #[cfg(windows)]
    #[test]
    fn with_exe_suffix_windows_explicit_path_that_exists_is_untouched() {
        let got = resolve_program_with(Some(r"C:\tools\herdr".to_string()), |_| true);
        assert_eq!(got, OsString::from(r"C:\tools\herdr"));
    }

    /// Windows: an explicit path that already carries an extension (e.g. `.exe`, `.cmd`) is
    /// left untouched, even when it does not exist as given.
    #[cfg(windows)]
    #[test]
    fn with_exe_suffix_windows_explicit_path_with_extension_is_untouched() {
        let got = resolve_program_with(Some(r"C:\tools\herdr.cmd".to_string()), |_| false);
        assert_eq!(got, OsString::from(r"C:\tools\herdr.cmd"));
    }

    /// `None`/empty still fall back to `"herdr"` on every platform (unchanged).
    #[test]
    fn resolve_program_with_none_or_empty_falls_back_to_herdr() {
        assert_eq!(
            resolve_program_with(None, |_| false),
            OsString::from("herdr")
        );
        assert_eq!(
            resolve_program_with(Some(String::new()), |_| false),
            OsString::from("herdr")
        );
    }

    const STALL_FIXTURE_NAME: &str = "herdr::tests::stalled_herdr_fixture";
    const STALL_FIXTURE_MARKER: &str = "herdr-fv-herdr-stall";

    /// Not a test of its own: `a_herdr_that_never_answers_is_given_up_on` runs this binary again as
    /// a herdr that stalls.
    #[test]
    fn stalled_herdr_fixture() {
        if std::env::args().any(|argument| argument == STALL_FIXTURE_MARKER) {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    #[test]
    fn a_herdr_that_never_answers_is_given_up_on() {
        assert_eq!(HERDR_TIMEOUT, Duration::from_secs(5));
        let program = std::env::current_exe().expect("test binary path");
        let started = Instant::now();
        let error = run_within(
            program.as_os_str(),
            &["--exact", STALL_FIXTURE_NAME, "--", STALL_FIXTURE_MARKER],
            Duration::from_millis(100),
        )
        .expect_err("a stalled herdr is a failure the caller can degrade on");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        // Bounded vs unbounded: the fixture stalls for 60s. See AGENTS.md, "Tests prove things
        // deterministically".
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "giving up must not wait out the stalled herdr: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_herdr_that_answers_returns_its_output_and_status() {
        let program = std::env::current_exe().expect("test binary path");
        let output = run_within(
            program.as_os_str(),
            &["--exact", STALL_FIXTURE_NAME],
            Duration::from_secs(30),
        )
        .expect("the fixture answers");
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("test result: ok"));
        assert!(
            RealRunner
                .run(OsStr::new("/no/such/program/herdr-fv"), &[])
                .is_err()
        );
    }
}
