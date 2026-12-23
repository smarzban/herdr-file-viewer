//! Shared subprocess reaping helpers.
//!
//! [`wait_until`] waits for a child through an absolute deadline; [`terminate_and_reap`]
//! kills and reaps on overrun. Used by the content renderer (`render.rs`) and the update
//! gateway (`update/gateway.rs`) so the timeout-kill semantics are defined once. [`capture`]
//! collects a child's output while staying ready to give up on it, for git (`git.rs`) and the herdr
//! CLI (`herdr.rs`).

use std::io::{Read, Write};
use std::path::PathBuf;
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
