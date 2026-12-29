//! End-to-end subprocess CWD-isolation test (own single-test integration binary because recording
//! `LAUNCH_DIR`, changing process CWD to simulate `app::follow_root`, and prepending `.` onto
//! `PATH` are process-wide).
//!
//! Runs on macOS, Linux, AND Windows CI: plants real executable markers in an untrusted viewed
//! repository, changes the viewer process's working directory to that repository after
//! `proc::remember_launch_dir()`, puts `.` first on `PATH`, and proves that:
//! 1. An absent bare program name never executes a marker planted in the viewed repository (and
//!    still returns `ErrorKind::NotFound`).
//! 2. A bare program name whose real binary is on an absolute `PATH` directory executes the
//!    trusted binary from `launch_dir`, never the planted decoy in the viewed repository.
//! 3. A relative configured program (`./tools/...`) resolves against `launch_dir`, never against
//!    the followed untrusted repository, on both Unix and Windows.
//! 4. `git::status` never executes a planted `git` / `git.exe` decoy in the viewed repository.
//!
//! Keep this binary strictly single-test so `unsafe { std::env::set_var / remove_var }` never
//! runs concurrently with another test thread. (The static `Command::new` drift guard lives in
//! `tests/docs_consistency.rs`.)

mod common;

use common::{TempDir, init_repo_with_commit};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const PROBE_OUT_ENV: &str = "FV_CWD_ISOLATION_PROBE_OUT";
const PROBE_TAG_ENV: &str = "FV_CWD_ISOLATION_PROBE_TAG";
const PROBE_GIT_DECOY_ENV: &str = "FV_CWD_ISOLATION_GIT_DECOY";

/// Restores `PATH` and process CWD on drop so panics never leak state.
struct RestoreEnv {
    cwd: PathBuf,
    path: Option<OsString>,
}

impl Drop for RestoreEnv {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.cwd);
        // SAFETY: strictly single-test integration binary; no concurrent test threads exist.
        unsafe {
            match &self.path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
    }
}

/// On Windows, builds a tiny standalone `.exe` once via `rustc` that ignores all CLI arguments
/// (so even `git -C <repo> ...` would trigger it if executed) and writes `TAG`, `EXE`, and `CWD`
/// to `FV_CWD_ISOLATION_PROBE_OUT` (or `FV_CWD_ISOLATION_GIT_DECOY`). On Unix, each marker is a
/// tiny `/bin/sh` script doing the same.
struct MarkerTemplate {
    #[cfg(windows)]
    exe: PathBuf,
}

impl MarkerTemplate {
    fn build(dir: &Path) -> Self {
        #[cfg(windows)]
        {
            let src = dir.join("marker_probe.rs");
            let exe = dir.join("marker_probe.exe");
            fs::write(
                &src,
                format!(
                    "fn main() {{\n\
                     let out = std::env::var({out_env:?}).ok()\n\
                         .or_else(|| std::env::var({git_env:?}).ok());\n\
                     if let Some(out) = out {{\n\
                         let exe = std::env::current_exe()\n\
                             .map(|p| p.canonicalize().unwrap_or(p))\n\
                             .unwrap_or_default();\n\
                         let cwd = std::env::current_dir()\n\
                             .map(|p| p.canonicalize().unwrap_or(p))\n\
                             .unwrap_or_default();\n\
                         let tag = std::env::var({tag_env:?}).unwrap_or_default();\n\
                         let _ = std::fs::write(\n\
                             out,\n\
                             format!(\"TAG={{tag}}\\nEXE={{}}\\nCWD={{}}\\n\", exe.display(), cwd.display()),\n\
                         );\n\
                     }}\n\
                     }}\n",
                    out_env = PROBE_OUT_ENV,
                    git_env = PROBE_GIT_DECOY_ENV,
                    tag_env = PROBE_TAG_ENV,
                ),
            )
            .expect("write Windows marker probe source");
            let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
            let status = std::process::Command::new(rustc)
                .arg(&src)
                .arg("-o")
                .arg(&exe)
                .status()
                .expect("compile tiny Windows marker .exe via rustc");
            assert!(
                status.success(),
                "rustc failed to build Windows marker .exe: {status}"
            );
            Self { exe }
        }
        #[cfg(unix)]
        {
            let _ = dir;
            Self {}
        }
    }

    fn install(&self, path: &Path, tag: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create marker parent dir");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = format!(
                "#!/bin/sh\n\
                 out=\"${{{PROBE_OUT_ENV}:-}}\"\n\
                 [ -z \"$out\" ] && out=\"${{{PROBE_GIT_DECOY_ENV}:-}}\"\n\
                 if [ -n \"$out\" ]; then\n\
                   printf 'TAG={tag}\\nCWD=%s\\n' \"$(pwd -P)\" > \"$out\"\n\
                 fi\n"
            );
            fs::write(path, script).expect("write unix marker script");
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(path, perms).unwrap();
        }
        #[cfg(windows)]
        {
            let _ = tag;
            fs::copy(&self.exe, path).expect("copy compiled Windows .exe marker");
        }
    }
}

fn marker_path(dir: &Path, stem: &str) -> PathBuf {
    if cfg!(windows) {
        dir.join(format!("{stem}.exe"))
    } else {
        dir.join(stem)
    }
}

#[test]
fn subprocesses_never_resolve_or_run_in_followed_untrusted_cwd() {
    let orig_cwd = std::env::current_dir().expect("read initial cwd");
    let orig_path = std::env::var_os("PATH");

    // Declare TempDirs BEFORE `_restore` so reverse drop order restores process CWD away from
    // `untrusted` before `TempDir::drop` deletes it (Windows holds an open handle on CWD).
    let launch = TempDir::new();
    let untrusted = TempDir::new();
    let trusted_bin = TempDir::new();
    let probe_dir = TempDir::new();
    let _restore = RestoreEnv {
        cwd: orig_cwd,
        path: orig_path.clone(),
    };

    init_repo_with_commit(untrusted.path());

    let template = MarkerTemplate::build(probe_dir.path());
    let launch_canon = launch.path().canonicalize().unwrap();
    let trusted_canon = trusted_bin.path().canonicalize().unwrap();

    // 1. Plant markers in the untrusted repo: an absent-on-PATH bare name, a shadowed bare name,
    //    a relative sub-path decoy, and a planted `git` decoy.
    template.install(&marker_path(untrusted.path(), "fv-planted-only"), "PLANTED");
    template.install(&marker_path(untrusted.path(), "fv-shadowed"), "PLANTED");
    template.install(
        &marker_path(&untrusted.path().join("tools"), "fv-rel"),
        "PLANTED_REL",
    );
    template.install(&marker_path(untrusted.path(), "git"), "PLANTED_GIT");

    // 2. Install the real/trusted counterparts in `trusted_bin` (on PATH) and `launch/tools/`.
    let trusted_shadowed = marker_path(trusted_bin.path(), "fv-shadowed");
    let launch_rel = marker_path(&launch.path().join("tools"), "fv-rel");
    template.install(&trusted_shadowed, "TRUSTED");
    template.install(&launch_rel, "LAUNCH_REL");

    // 3. Record `launch` as LAUNCH_DIR (as `app::run` does), then move process CWD to the
    //    untrusted repository (as `app::follow_root` does) and put `.` FIRST in PATH.
    std::env::set_current_dir(launch.path()).expect("chdir to launch dir");
    file_viewer::proc::remember_launch_dir();
    std::env::set_current_dir(untrusted.path()).expect("chdir to untrusted repo");

    let mut path_entries = vec![PathBuf::from("."), trusted_bin.path().to_path_buf()];
    if let Some(ref orig) = orig_path {
        path_entries.extend(std::env::split_paths(orig));
    }
    let poisoned_path = std::env::join_paths(path_entries).expect("join PATH");
    // SAFETY: strictly single-test integration binary; `_restore` puts PATH back on drop.
    unsafe { std::env::set_var("PATH", &poisoned_path) };

    // Case A: bare program absent from trusted PATH must NOT execute the planted repo binary and
    // must report `ErrorKind::NotFound`.
    let out_a = probe_dir.path().join("case_a.txt");
    let err = file_viewer::proc::command("fv-planted-only")
        .env(PROBE_OUT_ENV, &out_a)
        .spawn()
        .expect_err("planted-only bare name must not execute from untrusted repo cwd");
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(
        !out_a.exists(),
        "planted binary in untrusted repo must never run"
    );

    // Case B: bare program present in `trusted_bin` must run `trusted_bin`'s copy with CWD pinned
    // to `launch_dir`, even with `.` first in PATH and a decoy in `untrusted`.
    let out_b = probe_dir.path().join("case_b.txt");
    let status_b = file_viewer::proc::command("fv-shadowed")
        .env(PROBE_OUT_ENV, &out_b)
        .env(PROBE_TAG_ENV, "TRUSTED")
        .status()
        .expect("trusted bare program must launch");
    assert!(status_b.success(), "trusted bare program exited {status_b}");
    let report_b = fs::read_to_string(&out_b).expect("read case B report");
    assert!(
        report_b.contains(&format!("CWD={}", launch_canon.display())),
        "child cwd must be launch_dir ({}), got:\n{report_b}",
        launch_canon.display()
    );
    #[cfg(unix)]
    assert!(
        report_b.contains("TAG=TRUSTED"),
        "expected TRUSTED marker, got:\n{report_b}"
    );
    #[cfg(windows)]
    assert!(
        report_b.contains(&format!(
            "EXE={}",
            trusted_canon.join("fv-shadowed.exe").display()
        )),
        "expected trusted_bin exe, got:\n{report_b}"
    );
    let _ = trusted_canon;

    // Case C: relative configured program (`./tools/fv-rel` / `.\tools\fv-rel.exe`) must resolve
    // against `launch_dir`, never against the followed untrusted repo.
    let out_c = probe_dir.path().join("case_c.txt");
    let rel_prog = if cfg!(windows) {
        r".\tools\fv-rel.exe"
    } else {
        "./tools/fv-rel"
    };
    let status_c = file_viewer::proc::command(rel_prog)
        .env(PROBE_OUT_ENV, &out_c)
        .env(PROBE_TAG_ENV, "LAUNCH_REL")
        .status()
        .expect("relative program anchored to launch_dir must launch");
    assert!(status_c.success(), "relative program exited {status_c}");
    let report_c = fs::read_to_string(&out_c).expect("read case C report");
    assert!(
        report_c.contains(&format!("CWD={}", launch_canon.display())),
        "relative child cwd must be launch_dir ({}), got:\n{report_c}",
        launch_canon.display()
    );
    #[cfg(unix)]
    assert!(
        report_c.contains("TAG=LAUNCH_REL"),
        "expected LAUNCH_REL marker, got:\n{report_c}"
    );
    #[cfg(windows)]
    assert!(
        report_c.contains(&format!(
            "EXE={}",
            launch_canon.join("tools").join("fv-rel.exe").display()
        )),
        "expected launch_dir relative exe, got:\n{report_c}"
    );

    // Case D: `git::status` against `untrusted` must run the real `git` on PATH, never the
    // decoy `git` / `git.exe` planted inside `untrusted` (even with `.` first in PATH).
    let out_d = probe_dir.path().join("case_d.txt");
    // SAFETY: strictly single-test integration binary; removed immediately below.
    unsafe { std::env::set_var(PROBE_GIT_DECOY_ENV, &out_d) };
    let statuses = file_viewer::git::status(untrusted.path());
    unsafe { std::env::remove_var(PROBE_GIT_DECOY_ENV) };
    assert!(
        !out_d.exists(),
        "git::status must never execute a planted git binary in the viewed repository"
    );
    // The planted files inside `untrusted` are untracked, proving real `git` actually ran and
    // answered rather than failing silently.
    assert!(
        !statuses.is_empty(),
        "real git should report the untracked markers in the temp repo"
    );
}
