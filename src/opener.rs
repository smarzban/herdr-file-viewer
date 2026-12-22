//! Opener — the read-only OS-opener argv builder (AC-9, AC-10).
//!
//! The core of the Opener component: given an [`OsKind`], an [`OpenAction`], and a path,
//! [`opener_argv`] produces the exact argv to hand a file/dir off to the OS default app or file
//! manager, and the [`Opener`] seam ([`CommandOpener`]) spawns it through the injected editor
//! [`Spawner`]. It never mutates the file (AC-N1). The target OS is an explicit parameter (not
//! `cfg!(target_os)`) so all three platforms' argv are unit-testable on any host, and the path is
//! always carried as a single, un-shell-split argv element to keep spaces and metacharacters
//! literal (AC-9). The one non-pure input is reading `%SystemRoot%` on Windows to resolve
//! Explorer's absolute path (a security fix, not a hijackable bare name — see
//! [`windows_explorer_program`]).

use crate::editor::{SpawnError, Spawner};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

/// The target operating system whose opener convention to build for. An explicit parameter
/// (rather than compile-time `cfg!`) so every platform's argv is testable on any host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsKind {
    Mac,
    Linux,
    Windows,
}

/// What to do with the path: open it in the default app, or reveal it in a file manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAction {
    Open,
    Reveal,
}

/// Build the per-OS argv (argv[0] = program, rest = args) to open or reveal `path`.
///
/// The path is always placed as ONE argv element, never shell-split, so spaces and shell
/// metacharacters stay literal (AC-9). `OsString`s are built directly so non-UTF-8 paths are
/// preserved. On Linux, "reveal" opens the containing folder (there is no universal
/// select-in-file-manager); a path with no parent (e.g. `/`) falls back to itself. On Windows,
/// absolute drive and UNC paths are normalized to backslashes (since `git rev-parse --show-toplevel`
/// prints `/`), and the Explorer program is resolved to its **absolute** `%SystemRoot%\explorer.exe`
/// (not a hijackable bare name — see [`windows_explorer_program`]); this is the one non-pure input
/// (reading `%SystemRoot%`), unset on unix so the mapping stays host-testable. Actual Windows
/// default launches use [`windows_explorer_raw_arg`] so Explorer's `/select,"<path>"` syntax is not
/// corrupted by Rust's standard argument quoting.
pub fn opener_argv(os: OsKind, action: OpenAction, path: &Path) -> Vec<OsString> {
    match (os, action) {
        (OsKind::Mac, OpenAction::Open) => {
            vec![OsString::from("open"), path.as_os_str().to_owned()]
        }
        (OsKind::Mac, OpenAction::Reveal) => vec![
            OsString::from("open"),
            OsString::from("-R"),
            path.as_os_str().to_owned(),
        ],
        (OsKind::Linux, OpenAction::Open) => {
            vec![OsString::from("xdg-open"), path.as_os_str().to_owned()]
        }
        (OsKind::Linux, OpenAction::Reveal) => {
            let target = path.parent().unwrap_or(path);
            vec![OsString::from("xdg-open"), target.as_os_str().to_owned()]
        }
        (OsKind::Windows, OpenAction::Open) => {
            vec![
                windows_explorer_program(system_root().as_deref()),
                windows_backslashes(path),
            ]
        }
        (OsKind::Windows, OpenAction::Reveal) => {
            let mut s = OsString::from("/select,");
            s.push(windows_backslashes(path));
            vec![windows_explorer_program(system_root().as_deref()), s]
        }
    }
}

/// A short display label for the built-in OS opener (no concrete path), used by the Settings
/// help tab when `open` / `reveal` are unset. Mirrors [`opener_argv`]'s program (+ fixed flags).
pub fn default_opener_display(os: OsKind, action: OpenAction) -> String {
    match (os, action) {
        (OsKind::Mac, OpenAction::Open) => "open".to_owned(),
        (OsKind::Mac, OpenAction::Reveal) => "open -R".to_owned(),
        (OsKind::Linux, OpenAction::Open | OpenAction::Reveal) => "xdg-open".to_owned(),
        (OsKind::Windows, OpenAction::Open) => windows_explorer_program(system_root().as_deref())
            .to_string_lossy()
            .into_owned(),
        (OsKind::Windows, OpenAction::Reveal) => format!(
            "{} /select,<path>",
            windows_explorer_program(system_root().as_deref()).to_string_lossy()
        ),
    }
}

/// The current process's `%SystemRoot%`, if set and non-empty. Only meaningful on Windows;
/// unset on unix (so the Windows-arm tests resolve the bare-name fallback on a unix CI host).
fn system_root() -> Option<PathBuf> {
    std::env::var_os("SystemRoot")
        .filter(|r| !r.is_empty())
        .map(PathBuf::from)
}

/// Resolve the Windows Explorer program to an **absolute** `%SystemRoot%\explorer.exe`.
///
/// A bare `explorer` program name is subject to Windows' executable search order, which can
/// include the process working directory — here an *untrusted* browsed repo. An `explorer.exe`
/// planted in the repo could then be spawned when the user presses `O`/`R`, executing repo code
/// and breaking the read-only / no-repo-code boundary (constitution §1). Resolving via
/// `%SystemRoot%` closes that hole, mirroring the editor's Notepad default. Falls back to the
/// bare name only when `SystemRoot` is unset/empty (effectively never on real Windows).
fn windows_explorer_program(system_root: Option<&Path>) -> OsString {
    match system_root {
        Some(root) if !root.as_os_str().is_empty() => root.join("explorer.exe").into_os_string(),
        _ => OsString::from("explorer"),
    }
}

/// Normalize `/` separators to `\` on Windows absolute (drive or UNC) paths.
///
/// `git rev-parse --show-toplevel` prints forward slashes on Windows (`C:/Users/me/My Repo`),
/// and joining tree entries yields mixed separators (`C:/Users/me/My Repo\docs\example.pdf`),
/// which `explorer.exe` rejects by falling back to Documents. Checking [`is_windows_absolute`]
/// keeps Unix-style fixtures in cross-platform unit tests untouched.
fn windows_backslashes(path: &Path) -> OsString {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if !is_windows_absolute_wide(&wide) {
            return path.as_os_str().to_owned();
        }
        let normalized: Vec<u16> = wide
            .into_iter()
            .map(|unit| {
                if unit == b'/' as u16 {
                    b'\\' as u16
                } else {
                    unit
                }
            })
            .collect();
        OsString::from_wide(&normalized)
    }
    #[cfg(not(windows))]
    {
        let Some(text) = path.to_str() else {
            return path.as_os_str().to_owned();
        };
        if !is_windows_absolute(text) {
            return path.as_os_str().to_owned();
        }
        OsString::from(text.replace('/', "\\"))
    }
}

#[cfg(windows)]
fn is_windows_absolute_wide(wide: &[u16]) -> bool {
    let drive = wide.len() >= 3
        && wide[0] <= 0x7f
        && (wide[0] as u8).is_ascii_alphabetic()
        && wide[1] == b':' as u16
        && (wide[2] == b'/' as u16 || wide[2] == b'\\' as u16);
    let unc = wide.len() >= 2
        && ((wide[0] == b'\\' as u16 && wide[1] == b'\\' as u16)
            || (wide[0] == b'/' as u16 && wide[1] == b'/' as u16));
    drive || unc
}

#[cfg(not(windows))]
fn is_windows_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\');
    drive || path.starts_with(r"\\") || path.starts_with("//")
}

/// Format the single raw Windows command-line argument passed to `explorer.exe` via
/// `CommandExt::raw_arg`.
///
/// Rust's `Command::args` wraps any argument containing spaces in outer quotes, turning
/// `/select,C:\My Repo\a.pdf` into `"/select,C:\My Repo\a.pdf"` — a form `explorer.exe` rejects
/// (opening Documents instead). It also leaves paths containing `,` or `=` unquoted, which
/// Explorer splits as delimiters. Quoting only the path (`"<path>"` for Open, `/select,"<path>"`
/// for Reveal) matches Explorer's parser. Paths containing `"`, `\0`, `\r`, or `\n` are rejected
/// because `raw_arg` does no escaping (and those characters are illegal in Windows filenames).
pub fn windows_explorer_raw_arg(action: OpenAction, path: &Path) -> io::Result<OsString> {
    let normalized = windows_backslashes(path);
    if normalized
        .as_encoded_bytes()
        .iter()
        .any(|&b| matches!(b, b'"' | b'\0' | b'\r' | b'\n'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows Explorer path cannot contain quotes or control characters",
        ));
    }

    let trimmed = strip_non_root_trailing_backslashes(&normalized);
    // Avoid `\"` directly before a closing quote (e.g. a drive root like `C:\` or `\\?\C:\`),
    // which needs no quotes anyway unless it contains an Explorer delimiter.
    let ends_with_backslash = trimmed.as_encoded_bytes().ends_with(b"\\");
    let has_delimiter = trimmed
        .as_encoded_bytes()
        .iter()
        .any(|&b| matches!(b, b' ' | b'\t' | b',' | b'='));
    let quote_path = !ends_with_backslash || has_delimiter;

    let mut out = match action {
        OpenAction::Open => OsString::new(),
        OpenAction::Reveal => OsString::from("/select,"),
    };
    if quote_path {
        out.push("\"");
        out.push(&trimmed);
        out.push("\"");
    } else {
        out.push(&trimmed);
    }
    Ok(out)
}

/// Trim trailing backslashes on non-root Windows paths so quoting never places `\` immediately
/// before `"`. Keeps a drive root (`C:\`) and extended drive root (`\\?\C:\`) intact.
fn strip_non_root_trailing_backslashes(path: &OsStr) -> OsString {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let mut wide: Vec<u16> = path.encode_wide().collect();
        while wide.ends_with(&[b'\\' as u16]) && !is_windows_root_wide(&wide) {
            wide.pop();
        }
        OsString::from_wide(&wide)
    }
    #[cfg(not(windows))]
    {
        let Some(text) = path.to_str() else {
            return path.to_os_string();
        };
        let mut trimmed = text;
        while trimmed.ends_with('\\') && !is_windows_root_str(trimmed) {
            trimmed = &trimmed[..trimmed.len() - 1];
        }
        OsString::from(trimmed)
    }
}

#[cfg(windows)]
fn is_windows_root_wide(wide: &[u16]) -> bool {
    let drive_root = wide.len() == 3
        && wide[0] <= 0x7f
        && (wide[0] as u8).is_ascii_alphabetic()
        && wide[1] == b':' as u16
        && wide[2] == b'\\' as u16;
    let ext_drive_root = wide.len() == 7
        && wide[0] == b'\\' as u16
        && wide[1] == b'\\' as u16
        && wide[2] == b'?' as u16
        && wide[3] == b'\\' as u16
        && wide[4] <= 0x7f
        && (wide[4] as u8).is_ascii_alphabetic()
        && wide[5] == b':' as u16
        && wide[6] == b'\\' as u16;
    let unc_prefix = wide.len() == 2 && wide[0] == b'\\' as u16 && wide[1] == b'\\' as u16;
    drive_root || ext_drive_root || unc_prefix
}

#[cfg(not(windows))]
fn is_windows_root_str(path: &str) -> bool {
    let bytes = path.as_bytes();
    let drive_root =
        bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\';
    let ext_drive_root = bytes.len() == 7
        && bytes.starts_with(br"\\?\")
        && bytes[4].is_ascii_alphabetic()
        && bytes[5] == b':'
        && bytes[6] == b'\\';
    let unc_prefix = path == r"\\";
    drive_root || ext_drive_root || unc_prefix
}

/// The result of an OS hand-off attempt through the [`Opener`] seam. Mirrors the editor's
/// [`SpawnError`] split so the controller can word its notice accurately:
/// [`OpenerOutcome::NotLaunched`] means nothing ran (e.g. `xdg-open` missing) — "could not
/// open"; [`OpenerOutcome::NonZeroExit`] means the opener ran and returned a failing status.
#[derive(Debug, PartialEq, Eq)]
pub enum OpenerOutcome {
    /// The opener was spawned successfully (non-blocking success — the TUI keeps running).
    Launched,
    /// The opener process could not be started at all; the carried string is a human-readable
    /// reason (from the underlying `io::Error`).
    NotLaunched(String),
    /// The opener launched but exited non-zero; the carried string is a human-readable detail.
    NonZeroExit(String),
}

/// The read-only OS hand-off seam: open a path with its default app, or reveal it in the
/// file manager. Unlike the editor hand-off, these are **non-blocking** — they do not suspend
/// or take over the TUI's terminal (AC-1, AC-2, AC-7, AC-8). Never mutates the file (AC-N1).
pub trait Opener {
    /// Open `path` with the OS default application (non-blocking). (AC-1)
    fn open(&mut self, path: &Path) -> OpenerOutcome;
    /// Reveal `path` in the OS file manager (non-blocking). (AC-2)
    fn reveal(&mut self, path: &Path) -> OpenerOutcome;
}

/// The concrete [`Opener`]: builds the per-OS argv via [`opener_argv`] and hands it to the
/// injected [`Spawner`] (the same low-level seam the editor launcher reuses), so tests stay
/// hermetic — no real process is ever spawned here.
pub struct CommandOpener {
    os: OsKind,
    spawner: Box<dyn Spawner>,
    open_override: Option<Vec<OsString>>,
    reveal_override: Option<Vec<OsString>>,
}

impl CommandOpener {
    /// Create an opener for the given target OS, spawning through `spawner`. Uses the per-OS
    /// default argv for both actions; see [`Self::with_overrides`] to configure a replacement.
    pub fn new(os: OsKind, spawner: Box<dyn Spawner>) -> Self {
        Self {
            os,
            spawner,
            open_override: None,
            reveal_override: None,
        }
    }

    /// Configure optional per-action override argv (e.g. from user config). When `Some(prefix)`,
    /// the corresponding action spawns `prefix` with `path` appended as one trailing argv
    /// element instead of the per-OS default from [`opener_argv`] (AC-8); on Windows, absolute
    /// drive/UNC paths have `/` normalized to `\` before being appended. `None` leaves that
    /// action's default behavior unchanged (AC-12: no shell — the path is never concatenated).
    pub fn with_overrides(
        mut self,
        open: Option<Vec<OsString>>,
        reveal: Option<Vec<OsString>>,
    ) -> Self {
        self.open_override = open;
        self.reveal_override = reveal;
        self
    }

    /// Build the argv for `action`/`path` — the configured override (with `path` appended as
    /// one trailing element) if set, else the per-OS default — spawn it, and map the spawn
    /// result onto an [`OpenerOutcome`]. Default Windows Explorer launches use
    /// [`Spawner::spawn_raw_arg`] with [`windows_explorer_raw_arg`] so Explorer receives
    /// `"<path>"` / `/select,"<path>"` without CRT outer quoting. The only external effect goes
    /// through the injected [`Spawner`].
    fn run(&mut self, action: OpenAction, path: &Path) -> OpenerOutcome {
        let override_prefix = match action {
            OpenAction::Open => &self.open_override,
            OpenAction::Reveal => &self.reveal_override,
        };
        let result = match override_prefix {
            Some(prefix) if !prefix.is_empty() => {
                let mut argv = prefix.clone();
                argv.push(match self.os {
                    OsKind::Windows => windows_backslashes(path),
                    OsKind::Mac | OsKind::Linux => path.as_os_str().to_owned(),
                });
                self.spawner.spawn(&argv)
            }
            // An empty override (e.g. `open = ""`, or whitespace-only, tokenizes to no args) is
            // meaningless — building `argv = [path]` would spawn the SELECTED FILE itself as a
            // program. Fall through to the per-OS default instead of executing repo content.
            _ if self.os == OsKind::Windows => {
                let program = windows_explorer_program(system_root().as_deref());
                match windows_explorer_raw_arg(action, path) {
                    Ok(raw_arg) => self.spawner.spawn_raw_arg(&program, &raw_arg),
                    Err(e) => Err(SpawnError::NotLaunched(e)),
                }
            }
            _ => {
                let argv = opener_argv(self.os, action, path);
                self.spawner.spawn(&argv)
            }
        };
        match result {
            Ok(()) => OpenerOutcome::Launched,
            Err(SpawnError::NotLaunched(e)) => OpenerOutcome::NotLaunched(e.to_string()),
            Err(SpawnError::NonZeroExit(d)) => OpenerOutcome::NonZeroExit(d),
        }
    }
}

impl Opener for CommandOpener {
    fn open(&mut self, path: &Path) -> OpenerOutcome {
        self.run(OpenAction::Open, path)
    }

    fn reveal(&mut self, path: &Path) -> OpenerOutcome {
        self.run(OpenAction::Reveal, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::{SpawnError, Spawner};
    use std::cell::RefCell;
    use std::io;
    use std::rc::Rc;

    /// Which result the recorder returns for each `spawn` call.
    #[derive(Clone, Copy)]
    enum SpawnResult {
        Ok,
        NotLaunched,
        NonZeroExit,
    }

    /// A test double for [`Spawner`] that records every argv it is handed (into a shared
    /// `Vec` the test still holds after boxing) and returns a preconfigured result — the only
    /// spawn path, so no real process is ever launched (AC-13 hermeticity).
    struct RecordingSpawner {
        calls: Rc<RefCell<Vec<Vec<OsString>>>>,
        raw_calls: Rc<RefCell<Vec<(OsString, OsString)>>>,
        result: SpawnResult,
    }

    impl RecordingSpawner {
        fn new(result: SpawnResult) -> (Self, Rc<RefCell<Vec<Vec<OsString>>>>) {
            let (spawner, calls, _) = Self::new_with_raw(result);
            (spawner, calls)
        }

        #[allow(clippy::type_complexity)]
        fn new_with_raw(
            result: SpawnResult,
        ) -> (
            Self,
            Rc<RefCell<Vec<Vec<OsString>>>>,
            Rc<RefCell<Vec<(OsString, OsString)>>>,
        ) {
            let calls = Rc::new(RefCell::new(Vec::new()));
            let raw_calls = Rc::new(RefCell::new(Vec::new()));
            (
                Self {
                    calls: Rc::clone(&calls),
                    raw_calls: Rc::clone(&raw_calls),
                    result,
                },
                calls,
                raw_calls,
            )
        }

        fn outcome(&self) -> Result<(), SpawnError> {
            match self.result {
                SpawnResult::Ok => Ok(()),
                SpawnResult::NotLaunched => {
                    Err(SpawnError::NotLaunched(io::Error::other("missing")))
                }
                SpawnResult::NonZeroExit => Err(SpawnError::NonZeroExit("code 1".into())),
            }
        }
    }

    impl Spawner for RecordingSpawner {
        fn spawn(&mut self, argv: &[OsString]) -> Result<(), SpawnError> {
            self.calls.borrow_mut().push(argv.to_vec());
            self.outcome()
        }

        fn spawn_raw_arg(&mut self, program: &OsStr, raw_arg: &OsStr) -> Result<(), SpawnError> {
            self.raw_calls
                .borrow_mut()
                .push((program.to_os_string(), raw_arg.to_os_string()));
            self.outcome()
        }
    }

    #[test]
    fn command_opener_open_spawns_open_argv() {
        let (recorder, calls) = RecordingSpawner::new(SpawnResult::Ok);
        let mut opener = CommandOpener::new(OsKind::Linux, Box::new(recorder));
        let outcome = opener.open(Path::new("/a/b.txt"));
        assert_eq!(outcome, OpenerOutcome::Launched);
        let calls = calls.borrow();
        assert_eq!(calls.len(), 1, "exactly one spawn call");
        assert_eq!(
            calls[0],
            opener_argv(OsKind::Linux, OpenAction::Open, Path::new("/a/b.txt"))
        );
        assert_eq!(
            calls[0],
            vec![OsString::from("xdg-open"), OsString::from("/a/b.txt")]
        );
    }

    #[test]
    fn command_opener_reveal_spawns_reveal_argv() {
        let (recorder, calls) = RecordingSpawner::new(SpawnResult::Ok);
        let mut opener = CommandOpener::new(OsKind::Linux, Box::new(recorder));
        let outcome = opener.reveal(Path::new("/a/b.txt"));
        assert_eq!(outcome, OpenerOutcome::Launched);
        let calls = calls.borrow();
        assert_eq!(calls.len(), 1, "exactly one spawn call");
        assert_eq!(
            calls[0],
            opener_argv(OsKind::Linux, OpenAction::Reveal, Path::new("/a/b.txt"))
        );
        // Linux reveal opens the parent directory.
        assert_eq!(
            calls[0],
            vec![OsString::from("xdg-open"), OsString::from("/a")]
        );
    }

    #[test]
    fn command_opener_maps_not_launched() {
        let (recorder, _calls) = RecordingSpawner::new(SpawnResult::NotLaunched);
        let mut opener = CommandOpener::new(OsKind::Linux, Box::new(recorder));
        match opener.open(Path::new("/a/b.txt")) {
            OpenerOutcome::NotLaunched(msg) => assert!(
                msg.contains("missing"),
                "message should carry the io::Error detail, got {msg:?}"
            ),
            other => panic!("expected NotLaunched, got {other:?}"),
        }
    }

    #[test]
    fn command_opener_maps_non_zero_exit() {
        let (recorder, _calls) = RecordingSpawner::new(SpawnResult::NonZeroExit);
        let mut opener = CommandOpener::new(OsKind::Linux, Box::new(recorder));
        assert_eq!(
            opener.open(Path::new("/a/b.txt")),
            OpenerOutcome::NonZeroExit("code 1".into())
        );
    }

    #[test]
    fn command_opener_uses_only_injected_spawner() {
        // The injected recorder is the sole spawn path: it captures the call and no real
        // process runs (AC-13 hermeticity).
        let (recorder, calls) = RecordingSpawner::new(SpawnResult::Ok);
        let mut opener = CommandOpener::new(OsKind::Linux, Box::new(recorder));
        let outcome = opener.open(Path::new("/a/b.txt"));
        assert_eq!(outcome, OpenerOutcome::Launched);
        assert_eq!(
            calls.borrow().len(),
            1,
            "the recorder captured the call; nothing else spawned"
        );
    }

    #[test]
    fn mac_open_argv() {
        let path = Path::new("/abs/dir/file.rs");
        assert_eq!(
            opener_argv(OsKind::Mac, OpenAction::Open, path),
            vec![OsString::from("open"), OsString::from("/abs/dir/file.rs")]
        );
    }

    #[test]
    fn mac_reveal_argv() {
        let path = Path::new("/abs/dir/file.rs");
        assert_eq!(
            opener_argv(OsKind::Mac, OpenAction::Reveal, path),
            vec![
                OsString::from("open"),
                OsString::from("-R"),
                OsString::from("/abs/dir/file.rs"),
            ]
        );
    }

    #[test]
    fn linux_open_argv() {
        let path = Path::new("/abs/dir/file.rs");
        assert_eq!(
            opener_argv(OsKind::Linux, OpenAction::Open, path),
            vec![
                OsString::from("xdg-open"),
                OsString::from("/abs/dir/file.rs")
            ]
        );
    }

    #[test]
    fn linux_reveal_argv_is_parent() {
        let path = Path::new("/abs/dir/file.rs");
        assert_eq!(
            opener_argv(OsKind::Linux, OpenAction::Reveal, path),
            vec![OsString::from("xdg-open"), OsString::from("/abs/dir")]
        );
    }

    #[test]
    fn linux_reveal_parent_fallback_is_self() {
        let path = Path::new("/");
        assert_eq!(
            opener_argv(OsKind::Linux, OpenAction::Reveal, path),
            vec![OsString::from("xdg-open"), OsString::from("/")]
        );
    }

    #[test]
    fn windows_open_argv() {
        // argv[0] is the resolved Explorer program — bare `explorer` when `%SystemRoot%` is
        // unset (a unix CI host), the absolute `explorer.exe` on real Windows. Compute the
        // expected program the same way so the assertion is correct on either host.
        let prog = windows_explorer_program(system_root().as_deref());
        let path = Path::new("/abs/dir/file.rs");
        assert_eq!(
            opener_argv(OsKind::Windows, OpenAction::Open, path),
            vec![prog, OsString::from("/abs/dir/file.rs")]
        );
    }

    #[test]
    fn windows_reveal_argv_is_select_prefix() {
        let prog = windows_explorer_program(system_root().as_deref());
        let path = Path::new("/abs/dir/file.rs");
        assert_eq!(
            opener_argv(OsKind::Windows, OpenAction::Reveal, path),
            vec![prog, OsString::from("/select,/abs/dir/file.rs")]
        );
    }

    #[test]
    fn windows_explorer_program_absolute_from_system_root() {
        // With `%SystemRoot%` set, Explorer resolves under that root (its `explorer.exe`) — not
        // a hijackable bare name that Windows' search order could resolve from an untrusted repo
        // dir. Built via `join`, so the assertion is host-correct (the real `\` separation only
        // happens on Windows, where this actually runs); the point is that the root is applied,
        // not the bare fallback.
        let root = Path::new("C:\\Windows");
        let prog = windows_explorer_program(Some(root));
        assert_eq!(prog, root.join("explorer.exe").into_os_string());
        assert_ne!(
            prog,
            OsString::from("explorer"),
            "must not be the bare name"
        );
    }

    #[test]
    fn windows_explorer_program_falls_back_to_bare_when_unset_or_empty() {
        assert_eq!(windows_explorer_program(None), OsString::from("explorer"));
        assert_eq!(
            windows_explorer_program(Some(Path::new(""))),
            OsString::from("explorer")
        );
    }

    #[test]
    fn path_is_single_unmodified_element_open_on_unix() {
        // Spaces, a leading-dash-looking component, and a shell metacharacter must stay
        // literal and un-split (AC-9). On Windows, absolute drive/UNC paths normalize `/` → `\`,
        // which is tested separately below.
        let path = Path::new("/tmp/a dir/-weird;name.txt");
        let expected = path.as_os_str().to_owned();

        for os in [OsKind::Mac, OsKind::Linux] {
            let argv = opener_argv(os, OpenAction::Open, path);
            assert_eq!(argv.len(), 2, "{os:?} Open argv should be [prog, path]");
            assert_eq!(
                argv[1], expected,
                "{os:?} path must be one unmodified element"
            );
        }
    }

    #[test]
    fn windows_reveal_path_stays_single_element() {
        let path = Path::new("/tmp/a dir/-weird;name.txt");
        let argv = opener_argv(OsKind::Windows, OpenAction::Reveal, path);
        assert_eq!(argv.len(), 2);
        assert_eq!(
            argv[1],
            OsString::from("/select,/tmp/a dir/-weird;name.txt")
        );
    }

    fn windows_path_push(base: &str, child: &str) -> String {
        let mut out = base.to_string();
        if !out.is_empty() && !out.ends_with(['\\', '/']) {
            out.push('\\');
        }
        out.push_str(child);
        out
    }

    #[test]
    fn windows_open_and_reveal_rewrite_a_git_toplevel_mixed_separator_path() {
        let toplevel = "C:/Users/me/My Repo";
        let mixed = windows_path_push(&windows_path_push(toplevel, "docs"), "example.pdf");
        assert_eq!(
            mixed, r"C:/Users/me/My Repo\docs\example.pdf",
            "fixture must be the mixed path a Windows join produces"
        );
        let path = Path::new(&mixed);
        let native = r"C:\Users\me\My Repo\docs\example.pdf";
        let open = opener_argv(OsKind::Windows, OpenAction::Open, path);
        assert_eq!(open.len(), 2);
        assert_eq!(open[1], OsString::from(native));
        let reveal = opener_argv(OsKind::Windows, OpenAction::Reveal, path);
        assert_eq!(reveal.len(), 2);
        assert_eq!(reveal[1], OsString::from(format!("/select,{native}")));
    }

    #[test]
    fn windows_open_and_reveal_rewrite_a_network_share_path() {
        let native = r"\\server\share\repo\docs\example.pdf";
        for toplevel in ["//server/share/repo", r"\\server\share/repo"] {
            let mixed = windows_path_push(&windows_path_push(toplevel, "docs"), "example.pdf");
            let path = Path::new(&mixed);
            let open = opener_argv(OsKind::Windows, OpenAction::Open, path);
            assert_eq!(open[1], OsString::from(native), "open of {mixed}");
            let reveal = opener_argv(OsKind::Windows, OpenAction::Reveal, path);
            assert_eq!(
                reveal[1],
                OsString::from(format!("/select,{native}")),
                "reveal of {mixed}"
            );
        }
    }

    #[test]
    fn windows_open_and_reveal_keep_an_already_native_backslash_path() {
        let toplevel = r"C:\Users\me\My Repo";
        let native = windows_path_push(&windows_path_push(toplevel, "docs"), "example.pdf");
        assert_eq!(native, r"C:\Users\me\My Repo\docs\example.pdf");
        let path = Path::new(&native);
        let open = opener_argv(OsKind::Windows, OpenAction::Open, path);
        assert_eq!(open[1], OsString::from(&native));
        let reveal = opener_argv(OsKind::Windows, OpenAction::Reveal, path);
        assert_eq!(reveal[1], OsString::from(format!("/select,{native}")));
    }

    #[test]
    fn windows_custom_open_receives_native_separators() {
        let mixed = Path::new(r"C:/Users/me/My Repo\docs\example.pdf");
        let (recorder, calls, raw_calls) = RecordingSpawner::new_with_raw(SpawnResult::Ok);
        let mut opener = CommandOpener::new(OsKind::Windows, Box::new(recorder)).with_overrides(
            Some(vec![OsString::from("myopen")]),
            Some(vec![OsString::from("myreveal")]),
        );
        let native = OsString::from(r"C:\Users\me\My Repo\docs\example.pdf");
        assert_eq!(opener.open(mixed), OpenerOutcome::Launched);
        assert_eq!(
            calls.borrow()[0],
            vec![OsString::from("myopen"), native.clone()]
        );
        assert_eq!(opener.reveal(mixed), OpenerOutcome::Launched);
        assert_eq!(calls.borrow()[1], vec![OsString::from("myreveal"), native]);
        assert!(
            raw_calls.borrow().is_empty(),
            "custom Windows overrides must use standard argv, not Explorer raw_arg"
        );
    }

    #[test]
    fn windows_default_explorer_uses_raw_arg_with_quoted_path_for_spaces_commas_and_equals() {
        let prog = windows_explorer_program(system_root().as_deref());
        for (input, expected_native) in [
            (
                r"C:/Users/me/My Repo\docs\example.pdf",
                r"C:\Users\me\My Repo\docs\example.pdf",
            ),
            (
                r"C:/Users/me/repo\docs\report,final.pdf",
                r"C:\Users\me\repo\docs\report,final.pdf",
            ),
            (
                r"C:/Users/me/repo\docs\a=b&c.txt",
                r"C:\Users\me\repo\docs\a=b&c.txt",
            ),
            (
                r"//server/share/My Repo\docs\a,b & c.pdf",
                r"\\server\share\My Repo\docs\a,b & c.pdf",
            ),
        ] {
            let (recorder, calls, raw_calls) = RecordingSpawner::new_with_raw(SpawnResult::Ok);
            let mut opener = CommandOpener::new(OsKind::Windows, Box::new(recorder));
            let path = Path::new(input);
            assert_eq!(opener.open(path), OpenerOutcome::Launched);
            assert_eq!(opener.reveal(path), OpenerOutcome::Launched);
            assert!(
                calls.borrow().is_empty(),
                "default Windows Explorer must spawn via raw_arg, not CRT-quoted args"
            );
            let recorded = raw_calls.borrow();
            assert_eq!(recorded.len(), 2);
            assert_eq!(
                recorded[0],
                (
                    prog.clone(),
                    OsString::from(format!("\"{expected_native}\""))
                ),
                "open raw arg for {input}"
            );
            assert_eq!(
                recorded[1],
                (
                    prog.clone(),
                    OsString::from(format!("/select,\"{expected_native}\""))
                ),
                "reveal raw arg for {input}"
            );
        }
    }

    #[test]
    fn windows_explorer_raw_arg_handles_drive_roots_and_trailing_backslashes() {
        assert_eq!(
            windows_explorer_raw_arg(OpenAction::Open, Path::new("C:/")).unwrap(),
            OsString::from(r"C:\")
        );
        assert_eq!(
            windows_explorer_raw_arg(OpenAction::Reveal, Path::new("C:/")).unwrap(),
            OsString::from(r"/select,C:\")
        );
        assert_eq!(
            windows_explorer_raw_arg(OpenAction::Open, Path::new(r"C:/Users/me/My Repo\")).unwrap(),
            OsString::from(r#""C:\Users\me\My Repo""#)
        );
        assert_eq!(
            windows_explorer_raw_arg(OpenAction::Reveal, Path::new(r"C:/Users/me/My Repo\"))
                .unwrap(),
            OsString::from(r#"/select,"C:\Users\me\My Repo""#)
        );
    }

    #[test]
    fn windows_explorer_rejects_embedded_quotes_and_newlines() {
        for bad in [
            r#"C:\Users\me\bad"file.txt"#,
            "C:\\Users\\me\\bad\nfile.txt",
            "C:\\Users\\me\\bad\rfile.txt",
        ] {
            let (recorder, calls, raw_calls) = RecordingSpawner::new_with_raw(SpawnResult::Ok);
            let mut opener = CommandOpener::new(OsKind::Windows, Box::new(recorder));
            assert!(
                matches!(opener.reveal(Path::new(bad)), OpenerOutcome::NotLaunched(_)),
                "path {bad:?} must be rejected instead of breaking out of quotes"
            );
            assert!(calls.borrow().is_empty() && raw_calls.borrow().is_empty());
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_backslashes_preserves_unpaired_utf16_surrogates() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let mut units: Vec<u16> = "C:/Users/me/My Repo\\docs\\".encode_utf16().collect();
        units.push(0xD800); // unpaired surrogate
        units.extend(".txt".encode_utf16());
        let path = PathBuf::from(OsString::from_wide(&units));
        let normalized = windows_backslashes(&path);
        let got: Vec<u16> = normalized.encode_wide().collect();
        let mut expected: Vec<u16> = r"C:\Users\me\My Repo\docs\".encode_utf16().collect();
        expected.push(0xD800);
        expected.extend(".txt".encode_utf16());
        assert_eq!(got, expected);
    }

    #[test]
    fn unix_open_leaves_a_windows_looking_path_unchanged() {
        let path = Path::new(r"C:/Users/me/My Repo\docs\example.pdf");
        for os in [OsKind::Mac, OsKind::Linux] {
            let argv = opener_argv(os, OpenAction::Open, path);
            assert_eq!(
                argv[1],
                path.as_os_str(),
                "{os:?} must not rewrite separators"
            );
        }
    }

    #[test]
    fn with_overrides_open_replaces_default_argv() {
        // AC-8: a configured open override replaces the per-OS default entirely.
        let (recorder, calls) = RecordingSpawner::new(SpawnResult::Ok);
        let mut opener = CommandOpener::new(OsKind::Linux, Box::new(recorder)).with_overrides(
            Some(vec![OsString::from("myopen"), OsString::from("-x")]),
            None,
        );
        let outcome = opener.open(Path::new("/a/b.txt"));
        assert_eq!(outcome, OpenerOutcome::Launched);
        assert_eq!(
            calls.borrow()[0],
            vec![
                OsString::from("myopen"),
                OsString::from("-x"),
                OsString::from("/a/b.txt"),
            ]
        );
    }

    #[test]
    fn with_overrides_none_keeps_per_os_default() {
        // AC-8: `with_overrides(None, None)` (and plain `new`) must still produce the
        // existing per-OS default argv, unchanged.
        let (recorder, calls) = RecordingSpawner::new(SpawnResult::Ok);
        let mut opener =
            CommandOpener::new(OsKind::Linux, Box::new(recorder)).with_overrides(None, None);
        let outcome = opener.reveal(Path::new("/a/b.txt"));
        assert_eq!(outcome, OpenerOutcome::Launched);
        assert_eq!(
            calls.borrow()[0],
            opener_argv(OsKind::Linux, OpenAction::Reveal, Path::new("/a/b.txt"))
        );
    }

    #[test]
    fn with_overrides_path_is_distinct_trailing_element() {
        // AC-12: the override prefix is used verbatim (program untouched) and the path is
        // appended as one distinct trailing argv element — never concatenated or shell-split.
        let (recorder, calls) = RecordingSpawner::new(SpawnResult::Ok);
        let mut opener = CommandOpener::new(OsKind::Linux, Box::new(recorder))
            .with_overrides(Some(vec![OsString::from("my open")]), None);
        let outcome = opener.open(Path::new("/a/b.txt"));
        assert_eq!(outcome, OpenerOutcome::Launched);
        let calls = calls.borrow();
        assert_eq!(calls[0][0], OsString::from("my open"), "program untouched");
        assert_eq!(
            calls[0].last().unwrap(),
            &OsString::from("/a/b.txt"),
            "path is the last, distinct argv element"
        );
    }

    #[test]
    fn with_overrides_reveal_replaces_default_argv() {
        // AC-8: a configured `reveal` override reaches the spawn seam too — each of {open, reveal}
        // is covered, not just `open`.
        let (recorder, calls) = RecordingSpawner::new(SpawnResult::Ok);
        let mut opener = CommandOpener::new(OsKind::Linux, Box::new(recorder))
            .with_overrides(None, Some(vec![OsString::from("nautilus")]));
        let outcome = opener.reveal(Path::new("/a/b.txt"));
        assert_eq!(outcome, OpenerOutcome::Launched);
        assert_eq!(
            calls.borrow()[0],
            vec![OsString::from("nautilus"), OsString::from("/a/b.txt")],
        );
    }

    #[test]
    fn with_overrides_empty_prefix_falls_through_to_the_per_os_default() {
        // An empty override (e.g. `open = ""` tokenizes to no args) must NOT spawn the selected
        // file itself as a program — it falls through to the per-OS default argv.
        let (recorder, calls) = RecordingSpawner::new(SpawnResult::Ok);
        let mut opener = CommandOpener::new(OsKind::Linux, Box::new(recorder))
            .with_overrides(Some(vec![]), Some(vec![]));
        let outcome = opener.open(Path::new("/a/b.txt"));
        assert_eq!(outcome, OpenerOutcome::Launched);
        assert_eq!(
            calls.borrow()[0],
            opener_argv(OsKind::Linux, OpenAction::Open, Path::new("/a/b.txt")),
            "empty override falls through to the default, never [path] alone",
        );
    }

    // The Settings display label is a hand-written mirror of `opener_argv`'s program (+ its fixed
    // flags). Nothing but these tests ties the two together, so pin every branch: a change to
    // `opener_argv` that leaves the label behind makes the overlay lie about what `O`/`R` run.
    #[test]
    fn default_opener_display_matches_opener_argv_program_on_unix() {
        let path = Path::new("/abs/dir/file.rs");
        for (os, action, expected) in [
            (OsKind::Mac, OpenAction::Open, "open"),
            (OsKind::Mac, OpenAction::Reveal, "open -R"),
            (OsKind::Linux, OpenAction::Open, "xdg-open"),
            (OsKind::Linux, OpenAction::Reveal, "xdg-open"),
        ] {
            let shown = default_opener_display(os, action);
            assert_eq!(shown, expected, "{os:?}/{action:?} label");
            // The label's program must be argv[0] of what actually spawns.
            let argv0 = opener_argv(os, action, path)[0]
                .to_string_lossy()
                .into_owned();
            assert_eq!(
                shown.split(' ').next().unwrap(),
                argv0,
                "{os:?}/{action:?}: label program must be argv[0] of opener_argv",
            );
        }
    }

    #[test]
    fn default_opener_display_windows_mirrors_explorer_program_and_select_flag() {
        // Windows resolves the explorer program from %SystemRoot% (absolute, non-hijackable), so
        // the label must carry that same resolution rather than a bare name.
        let path = Path::new("C:\\dir\\file.rs");
        let expected_program = windows_explorer_program(system_root().as_deref())
            .to_string_lossy()
            .into_owned();

        let open = default_opener_display(OsKind::Windows, OpenAction::Open);
        assert_eq!(open, expected_program);
        assert_eq!(
            OsString::from(&open),
            opener_argv(OsKind::Windows, OpenAction::Open, path)[0],
            "the open label must be argv[0] of opener_argv",
        );

        let reveal = default_opener_display(OsKind::Windows, OpenAction::Reveal);
        assert_eq!(reveal, format!("{expected_program} /select,<path>"));
        assert!(
            reveal.starts_with(&expected_program),
            "the reveal label must start with the resolved explorer program: {reveal}",
        );
        // `/select,` is what makes Reveal reveal rather than open; the label must show it.
        assert!(
            opener_argv(OsKind::Windows, OpenAction::Reveal, path)[1]
                .to_string_lossy()
                .starts_with("/select,"),
            "opener_argv reveal still uses the /select, flag the label advertises",
        );
    }

    #[test]
    fn default_opener_display_open_and_reveal_are_not_crossed() {
        // The one mistake a per-OS label table invites: wiring Open's label to Reveal.
        for os in [OsKind::Mac, OsKind::Windows] {
            assert_ne!(
                default_opener_display(os, OpenAction::Open),
                default_opener_display(os, OpenAction::Reveal),
                "{os:?}: Open and Reveal labels must differ",
            );
        }
    }
}
