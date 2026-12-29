//! End-to-end subprocess CWD-isolation tests (own integration binary because recording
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
//! 5. No non-test source line outside `src/proc.rs` (and `src/git.rs`'s relative-repo fallback)
//!    bypasses `proc::command` with a raw `Command::new`.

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
        // SAFETY: isolated single-test integration binary; restored on drop.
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
    let _restore = RestoreEnv {
        cwd: orig_cwd,
        path: orig_path.clone(),
    };

    let launch = TempDir::new();
    let untrusted = TempDir::new();
    let trusted_bin = TempDir::new();
    let probe_dir = TempDir::new();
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
    // SAFETY: isolated integration binary; `_restore` puts PATH back on drop.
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
    // SAFETY: isolated integration binary; removed immediately below.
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

/// Extract production (non-`#[cfg(test)]`) source lines with their 1-based line numbers.
///
/// Unlike splitting at the first `#[cfg(test)]`, this skips only each item, statement, or struct
/// field actually annotated by `#[cfg(test)]` / `#[cfg(all(test, ...))]` (balancing braces,
/// parens, brackets, and generics while ignoring strings, chars, and comments), so production
/// code that follows inline `#[cfg(test)]` helpers or fields is still scanned.
fn extract_production_lines(src: &str) -> Vec<(usize, &str)> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut test_ranges: Vec<(usize, usize)> = Vec::new();

    // Advance past a Rust comment or string/char literal starting at `i`; returns new index if
    // consumed, or `None` if `bytes[i]` is normal code.
    fn skip_non_code(bytes: &[u8], i: usize) -> Option<usize> {
        let len = bytes.len();
        // Line comment `//...`
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            let mut j = i + 2;
            while j < len && bytes[j] != b'\n' {
                j += 1;
            }
            return Some(j);
        }
        // Nested block comment `/* ... */`
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let mut j = i + 2;
            let mut depth = 1usize;
            while j + 1 < len && depth > 0 {
                if bytes[j] == b'/' && bytes[j + 1] == b'*' {
                    depth += 1;
                    j += 2;
                } else if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            return Some(j);
        }
        // Raw string `r#"..."#` / `br#"..."#`
        let raw_start = if bytes[i] == b'r' {
            Some(i + 1)
        } else if i + 1 < len && bytes[i] == b'b' && bytes[i + 1] == b'r' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_start {
            let mut hashes = 0usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                j += 1;
                while j < len {
                    if bytes[j] == b'"' {
                        let mut k = j + 1;
                        let mut matched = 0usize;
                        while k < len && matched < hashes && bytes[k] == b'#' {
                            matched += 1;
                            k += 1;
                        }
                        if matched == hashes {
                            return Some(k);
                        }
                    }
                    j += 1;
                }
                return Some(len);
            }
        }
        // Quoted string `"..."` / `b"..."`
        let str_start = if bytes[i] == b'"' {
            Some(i + 1)
        } else if i + 1 < len && bytes[i] == b'b' && bytes[i + 1] == b'"' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = str_start {
            while j < len {
                if bytes[j] == b'\\' {
                    j += 2;
                } else if bytes[j] == b'"' {
                    return Some(j + 1);
                } else {
                    j += 1;
                }
            }
            return Some(len);
        }
        // Char/byte literal `'x'` / `'\''` / `b'x'` (distinguish from lifetime `'a`)
        let char_start = if bytes[i] == b'\'' {
            Some(i + 1)
        } else if i + 1 < len && bytes[i] == b'b' && bytes[i + 1] == b'\'' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(j) = char_start {
            if j + 1 < len && bytes[j] == b'\\' {
                let mut k = j + 2;
                while k < len && bytes[k] != b'\'' && bytes[k] != b'\n' {
                    k += 1;
                }
                if k < len && bytes[k] == b'\'' {
                    return Some(k + 1);
                }
            } else if j + 1 < len && bytes[j + 1] == b'\'' {
                return Some(j + 2);
            }
        }
        None
    }

    fn is_cfg_test_attr(attr_body: &str) -> bool {
        let compact: String = attr_body.chars().filter(|c| !c.is_whitespace()).collect();
        compact == "cfg(test)"
            || (compact.starts_with("cfg(all(")
                && (compact.contains("(test,")
                    || compact.contains(",test,")
                    || compact.contains(",test)")))
    }

    fn skip_attr(bytes: &[u8], i: usize) -> Option<(usize, usize, usize)> {
        if i + 1 >= bytes.len() || bytes[i] != b'#' || bytes[i + 1] != b'[' {
            return None;
        }
        let body_start = i + 2;
        let mut j = body_start;
        let mut depth = 1usize;
        while j < bytes.len() && depth > 0 {
            if let Some(next) = skip_non_code(bytes, j) {
                j = next;
                continue;
            }
            match bytes[j] {
                b'[' => depth += 1,
                b']' => depth -= 1,
                _ => {}
            }
            j += 1;
        }
        Some((body_start, j.saturating_sub(1), j))
    }

    let mut i = 0;
    while i < len {
        if let Some(next) = skip_non_code(bytes, i) {
            i = next;
            continue;
        }
        if let Some((body_start, body_end, attr_end)) = skip_attr(bytes, i) {
            let body = &src[body_start..body_end];
            if is_cfg_test_attr(body) {
                let span_start = i;
                let mut j = attr_end;
                // Skip whitespace, comments, and any stacked attributes before the annotated item.
                loop {
                    while j < len && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if let Some(next) = skip_non_code(bytes, j) {
                        j = next;
                        continue;
                    }
                    if let Some((_, _, next)) = skip_attr(bytes, j) {
                        j = next;
                        continue;
                    }
                    break;
                }
                // Consume the single annotated item, statement, or struct field.
                let mut brace = 0usize;
                let mut paren = 0usize;
                let mut bracket = 0usize;
                let mut angle = 0usize;
                let mut seen_brace = false;
                while j < len {
                    if let Some(next) = skip_non_code(bytes, j) {
                        j = next;
                        continue;
                    }
                    match bytes[j] {
                        b'{' => {
                            brace += 1;
                            seen_brace = true;
                        }
                        b'}' => {
                            brace = brace.saturating_sub(1);
                            if seen_brace && brace == 0 {
                                j += 1;
                                break;
                            }
                        }
                        b'(' => paren += 1,
                        b')' => paren = paren.saturating_sub(1),
                        b'[' => bracket += 1,
                        b']' => bracket = bracket.saturating_sub(1),
                        b'<' if !seen_brace => angle += 1,
                        b'>' if !seen_brace => {
                            let is_arrow = j > 0 && matches!(bytes[j - 1], b'-' | b'=');
                            if !is_arrow {
                                angle = angle.saturating_sub(1);
                            }
                        }
                        b';' if !seen_brace && paren == 0 && bracket == 0 => {
                            j += 1;
                            break;
                        }
                        b',' if !seen_brace && paren == 0 && bracket == 0 && angle == 0 => {
                            j += 1;
                            break;
                        }
                        _ => {}
                    }
                    j += 1;
                }
                test_ranges.push((span_start, j));
                i = j;
                continue;
            }
            i = attr_end;
            continue;
        }
        i += 1;
    }

    let mut out = Vec::new();
    let mut offset = 0usize;
    for (idx, line) in src.split_inclusive('\n').enumerate() {
        let start = offset;
        let end = offset + line.len();
        offset = end;
        let stripped = line.trim_end_matches(['\r', '\n']);
        let lead = stripped.len() - stripped.trim_start().len();
        let content_start = start + lead;
        let content_end = start + stripped.len();
        let in_test = content_start < content_end
            && test_ranges
                .iter()
                .any(|&(ts, te)| content_start >= ts && content_end <= te);
        if !in_test {
            out.push((idx + 1, stripped));
        }
    }
    out
}

fn find_raw_command_new_violations(rel: &str, content: &str) -> Vec<String> {
    let mut violations = Vec::new();
    for (line_no, line) in extract_production_lines(content) {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            continue;
        }
        let git_relative_fallback =
            rel == "git.rs" && line.contains("crate::proc::resolve_program(");
        if line.contains("Command::new(") && !git_relative_fallback {
            violations.push(format!("src/{rel}:{line_no}: {trimmed}"));
        }
    }
    violations
}

/// Drift guard: every non-test subprocess in `src/` must go through `proc::command` (with
/// `src/git.rs`'s relative-repo fallback as the sole `proc::resolve_program` exception) so a new
/// caller cannot re-introduce a raw `Command::new(...)` that resolves from the followed untrusted
/// cwd.
#[test]
fn production_src_never_calls_raw_command_new_outside_proc_and_git_fallback() {
    // Prove the scanner keeps checking production code AFTER inline `#[cfg(test)]` statements,
    // struct fields, and helper functions — and rejects `resolve_program` outside `git.rs`.
    let synthetic = r#"
struct Foo {
    #[cfg(test)]
    hook: Option<Box<dyn FnMut() + Send>>,
    real: bool,
}
impl Foo {
    fn work(&self) {
        #[cfg(test)]
        tests::COUNT.set(1);
        #[cfg(all(test, unix))]
        fn helper() { let _ = Command::new("allowed-in-test"); }
        let _ = Command::new("must-be-caught");
        let _ = Command::new(crate::proc::resolve_program(OsStr::new("also-caught")));
    }
}
#[cfg(test)]
mod tests {
    fn ok() { let _ = Command::new("allowed-in-mod-tests"); }
}
"#;
    let caught = find_raw_command_new_violations("example.rs", synthetic);
    assert_eq!(
        caught.len(),
        2,
        "drift guard must catch production Command::new after inline #[cfg(test)] items and \
         reject resolve_program outside git.rs: {caught:?}"
    );
    assert!(caught[0].contains("must-be-caught"));
    assert!(caught[1].contains("also-caught"));

    fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_rs(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs(&src_root, &mut files);

    let mut violations = Vec::new();
    let mut controller_max_line = 0usize;
    for file in files {
        let rel = file
            .strip_prefix(&src_root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if rel == "proc.rs" {
            continue;
        }
        let content = fs::read_to_string(&file).unwrap();
        if rel == "controller/mod.rs" {
            controller_max_line = extract_production_lines(&content)
                .last()
                .map(|&(n, _)| n)
                .unwrap_or(0);
        }
        violations.extend(find_raw_command_new_violations(&rel, &content));
    }

    assert!(
        controller_max_line > 4000,
        "drift guard must scan past inline #[cfg(test)] lines in src/controller/mod.rs \
         (reached line {controller_max_line})"
    );
    assert!(
        violations.is_empty(),
        "production code must build subprocesses via `crate::proc::command` instead of raw \
         `Command::new(...)`:\n{}",
        violations.join("\n")
    );
}
