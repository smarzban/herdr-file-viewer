//! Shared subprocess reaping helpers.
//!
//! [`wait_until`] waits for a child through an absolute deadline; [`terminate_and_reap`]
//! kills and reaps on overrun. Used by the content renderer (`render.rs`) and the update
//! gateway (`update/gateway.rs`) so the timeout-kill semantics are defined once. [`capture`]
//! collects a child's output while staying ready to give up on it, for git (`git.rs`) and the herdr
//! CLI (`herdr.rs`).

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{OnceLock, mpsc};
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

/// Run `cmd` and collect up to `cap` bytes of its stdout, asking `give_up` every
/// [`POLL_INTERVAL`] whether the answer is still wanted, until the child has exited.
///
/// The output is read on its own thread, because a read blocks for as long as the child is silent.
/// That thread is never joined: a process the child left behind can hold the pipe open, and the
/// caller must not wait for it.
pub fn capture(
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
    let (sender, receiver) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.take(cap).read_to_end(&mut buf);
            let _ = sender.send(buf);
        });
    }
    let stdout = loop {
        match receiver.recv_timeout(POLL_INTERVAL) {
            Ok(stdout) => break stdout,
            Err(mpsc::RecvTimeoutError::Timeout) if give_up() => {
                let _ = terminate_and_reap(&mut child);
                return Err(CaptureError::GaveUp);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break Vec::new(),
        }
    };
    if stdout.len() as u64 >= cap {
        // Nobody reads the rest, so the child may be blocked writing it.
        let status = terminate_and_reap(&mut child);
        return Ok(Captured { stdout, status });
    }
    // The end of its output normally means the child is exiting, but it can close stdout and stay.
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(Captured {
                    stdout,
                    status: Some(status),
                });
            }
            Ok(None) if !give_up() => sleep_before_next_poll(started, started + EXIT_GRACE),
            Ok(None) => {
                let _ = terminate_and_reap(&mut child);
                return Err(CaptureError::GaveUp);
            }
            Err(_) => {
                let _ = terminate_and_reap(&mut child);
                return Ok(Captured {
                    stdout,
                    status: None,
                });
            }
        }
        if started.elapsed() >= EXIT_GRACE {
            let status = terminate_and_reap(&mut child);
            return Ok(Captured { stdout, status });
        }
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
        // Bounded vs unbounded, as in `wait_until_times_out_and_reaps_a_stalled_child`.
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "giving up must not wait out the stalled child: {:?}",
            started.elapsed()
        );
    }

    /// A child that closes its stdout has not exited. Giving up must still work from there on.
    #[cfg(unix)]
    #[test]
    fn capture_gives_up_on_a_child_that_closed_its_output_and_stayed() {
        let started = Instant::now();
        let result = capture(
            Command::new("/bin/sh").args(["-c", "echo said; exec >&-; exec sleep 60"]),
            u64::MAX,
            &|| started.elapsed() > Duration::from_millis(100),
        );
        assert_eq!(result.map(|_| ()), Err(CaptureError::GaveUp));
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "giving up must not wait for the child, nor for its grace: {:?}",
            started.elapsed()
        );
    }
}
