//! Host Adapter — herdr query seam (AC-3, AC-15).
//!
//! Provides the [`HerdrCli`] trait as the substitution point for all herdr JSON queries,
//! and [`LiveHerdr`] as the real implementation. Tests of its callers inject a fake
//! [`CommandRunner`]; those of [`RealRunner`] itself start their own test binary, never herdr.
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

/// How long the viewer waits for a herdr command. They answer over a local socket in milliseconds,
/// and they run on the input thread, so a herdr that never answers must not freeze the viewer with
/// it.
const HERDR_TIMEOUT: Duration = Duration::from_secs(5);

/// The real [`CommandRunner`]: starts the program and collects its output.
pub struct RealRunner {
    /// After this long the program is killed and the command fails with
    /// [`io::ErrorKind::TimedOut`]. `None` waits for as long as it takes.
    timeout: Option<Duration>,
}

impl CommandRunner for RealRunner {
    fn run(&self, program: &OsStr, args: &[&str]) -> io::Result<Output> {
        let started = Instant::now();
        let mut command = Command::new(program);
        crate::proc::in_launch_dir(&mut command).args(args);
        let captured = crate::proc::capture(&mut command, u64::MAX, &|| {
            self.timeout
                .is_some_and(|timeout| started.elapsed() >= timeout)
        })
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
    /// otherwise `"herdr"` (expected on `$PATH`). A command that is not answered within
    /// [`HERDR_TIMEOUT`] fails.
    pub fn from_env() -> Self {
        Self::from_env_waiting(Some(HERDR_TIMEOUT))
    }

    /// [`from_env`](Self::from_env) for a caller whose request must not be reported as failed while
    /// herdr may still carry it out: it waits for the answer however long that takes.
    pub fn patient_from_env() -> Self {
        Self::from_env_waiting(None)
    }

    fn from_env_waiting(timeout: Option<Duration>) -> Self {
        Self {
            program: resolve_program(std::env::var("HERDR_BIN_PATH").ok()),
            runner: RealRunner { timeout },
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

    const FIXTURE_NAME: &str = "herdr::tests::herdr_fixture";
    const STALL: &str = "herdr-fv-herdr-stall";
    const REFUSE: &str = "herdr-fv-herdr-refuse";
    /// More than a pipe holds, so an answer that is cut short or never read to its end shows.
    const LARGE_ANSWER: usize = 300_000;

    /// Not a test of its own: the tests below run this binary again as the herdr they need.
    #[test]
    fn herdr_fixture() {
        use std::io::Write;
        let asked_to = |marker: &str| std::env::args().any(|argument| argument == marker);
        if asked_to(STALL) {
            std::thread::sleep(Duration::from_secs(60));
        }
        if asked_to(REFUSE) {
            let mut out = io::stdout();
            // Written past the test harness's capture, and not text.
            out.write_all(&vec![0xff; LARGE_ANSWER]).unwrap();
            out.flush().unwrap();
            std::process::exit(3);
        }
    }

    fn run_fixture(timeout: Option<Duration>, marker: &str) -> io::Result<Output> {
        let program = std::env::current_exe().expect("test binary path");
        RealRunner { timeout }.run(
            program.as_os_str(),
            &["--exact", FIXTURE_NAME, "--nocapture", "--", marker],
        )
    }

    #[test]
    fn a_herdr_that_never_answers_is_given_up_on() {
        let started = Instant::now();
        let error = run_fixture(Some(Duration::from_millis(100)), STALL)
            .expect_err("a stalled herdr is a failure the caller can degrade on");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        // Bounded vs unbounded: the fixture stalls for 60s. See AGENTS.md, "Tests prove things
        // deterministically".
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "giving up must not wait out the stalled herdr: {:?}",
            started.elapsed()
        );
    }

    /// The viewer gives up after five seconds. The root picker does not give up at all: herdr can
    /// open the pane late, and a picker that had called that a failure would open a second one.
    #[test]
    fn only_the_viewer_gives_up_on_herdr() {
        assert_eq!(
            LiveHerdr::from_env().runner.timeout,
            Some(Duration::from_secs(5))
        );
        assert_eq!(LiveHerdr::patient_from_env().runner.timeout, None);
    }

    /// Its answer comes back as it was given: the exit status, and every byte, however many there
    /// are and whether or not they are text.
    #[test]
    fn a_herdr_that_answers_returns_its_output_and_status() {
        for timeout in [None, Some(Duration::from_secs(30))] {
            let refused = run_fixture(timeout, REFUSE).expect("the fixture answers");
            assert_eq!(refused.status.code(), Some(3));
            let answer = refused.stdout.iter().filter(|byte| **byte == 0xff);
            assert_eq!(answer.count(), LARGE_ANSWER);
            assert!(
                run_fixture(timeout, "")
                    .expect("the fixture answers")
                    .status
                    .success()
            );
            assert!(
                RealRunner { timeout }
                    .run(OsStr::new("/no/such/program/herdr-fv"), &[])
                    .is_err()
            );
        }
    }
}
