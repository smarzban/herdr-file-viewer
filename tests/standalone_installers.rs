//! Hermetic tests for the standalone installers (`scripts/install.sh`, `scripts/install.ps1`)
//! and the Homebrew tap formula generator (`scripts/render-homebrew-formula.sh`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[cfg(unix)]
mod unix_installers {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "fv-installer-{label}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_executable(path: &Path, body: &str) {
        fs::write(path, body).expect("write executable script");
        let mut perms = fs::metadata(path).expect("stat script").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).expect("chmod +x");
    }

    fn sha256_file(path: &Path) -> String {
        if let Ok(out) = Command::new("sha256sum").arg(path).output()
            && out.status.success()
        {
            return String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .next()
                .expect("sha256sum hex")
                .to_lowercase();
        }
        let out = Command::new("shasum")
            .args(["-a", "256"])
            .arg(path)
            .output()
            .expect("run shasum -a 256");
        assert!(out.status.success(), "shasum failed");
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .expect("shasum hex")
            .to_lowercase()
    }

    fn install_sh() -> PathBuf {
        repo_root().join("scripts/install.sh")
    }

    fn render_formula_sh() -> PathBuf {
        repo_root().join("scripts/render-homebrew-formula.sh")
    }

    /// Create a stub `bin/` directory containing fake `uname` and `curl` scripts that serve files
    /// from `fixtures_dir` and enforce that `install.sh` passes `--proto =https`,
    /// `--proto-redir =https`, `--tlsv1.2`, and `-L` (follow redirects, including combined `-fsSL`).
    fn setup_stubs(
        root: &Path,
        os: &str,
        arch: &str,
        latest_redirect: &str,
        fixtures_dir: &Path,
    ) -> (PathBuf, PathBuf) {
        let stub_bin = root.join("stub-bin");
        fs::create_dir_all(&stub_bin).expect("create stub-bin");
        let curl_log = root.join("curl.log");

        write_executable(
            &stub_bin.join("uname"),
            &format!(
                "#!/bin/sh\ncase \"$1\" in\n  -s) printf '%s\\n' '{os}' ;;\n  -m) printf '%s\\n' '{arch}' ;;\n  *) exit 1 ;;\nesac\n"
            ),
        );

        let fixtures_str = fixtures_dir.display();
        let log_str = curl_log.display();
        write_executable(
            &stub_bin.join("curl"),
            &format!(
                r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> '{log_str}'
has_proto=0
has_redir=0
has_tls=0
has_location=0
has_fail=0
out=""
write_out=""
url=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --proto)
      [ "${{2:-}}" = "=https" ] && has_proto=1
      shift 2
      ;;
    --proto-redir)
      [ "${{2:-}}" = "=https" ] && has_redir=1
      shift 2
      ;;
    --tlsv1.2)
      has_tls=1
      shift
      ;;
    --location)
      has_location=1
      shift
      ;;
    --fail)
      has_fail=1
      shift
      ;;
    -o)
      out="$2"
      shift 2
      ;;
    -w)
      write_out="$2"
      shift 2
      ;;
    -*)
      case "$1" in
        *L*) has_location=1 ;;
      esac
      case "$1" in
        *f*) has_fail=1 ;;
      esac
      shift
      ;;
    *)
      url="$1"
      shift
      ;;
  esac
done
[ "$has_proto" = 1 ] || {{ echo "missing --proto =https" >&2; exit 90; }}
[ "$has_redir" = 1 ] || {{ echo "missing --proto-redir =https" >&2; exit 91; }}
[ "$has_tls" = 1 ] || {{ echo "missing --tlsv1.2" >&2; exit 92; }}
[ "$has_location" = 1 ] || {{ echo "missing -L/--location" >&2; exit 94; }}
[ "$has_fail" = 1 ] || {{ echo "missing -f/--fail" >&2; exit 95; }}

case "$url" in
  https://github.com/smarzban/file-viewer/releases/latest)
    if [ "$write_out" = '%{{url_effective}}' ]; then
      printf '%s' '{latest_redirect}'
      exit 0
    fi
    exit 22
    ;;
  https://github.com/smarzban/file-viewer/releases/download/*/*)
    rel="${{url#https://github.com/smarzban/file-viewer/releases/download/}}"
    src="{fixtures_str}/$rel"
    if [ -f "$src" ]; then
      cp "$src" "$out"
      exit 0
    fi
    exit 22
    ;;
  *)
    echo "unexpected curl url: $url" >&2
    exit 93
    ;;
esac
"#
            ),
        );

        (stub_bin, curl_log)
    }

    fn path_with_prefix(prefix: &Path) -> String {
        let base = std::env::var("PATH").unwrap_or_default();
        format!("{}:{base}", prefix.display())
    }

    #[test]
    fn install_sh_help_exits_zero_and_documents_env_vars() {
        let out = Command::new("sh")
            .arg(install_sh())
            .arg("--help")
            .output()
            .expect("run install.sh --help");
        assert!(
            out.status.success(),
            "install.sh --help failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("FILE_VIEWER_VERSION"));
        assert!(stdout.contains("FILE_VIEWER_INSTALL_DIR"));
    }

    #[test]
    fn install_sh_uses_default_home_local_bin_when_install_dir_unset() {
        let temp = TempDir::new("default-home");
        let fixtures = temp.path().join("fixtures");
        let rel_dir = fixtures.join("v1.19.0");
        fs::create_dir_all(&rel_dir).expect("create v1.19.0 dir");
        let fake_home = temp.path().join("home");
        fs::create_dir_all(&fake_home).expect("create fake HOME");

        let asset = rel_dir.join("file-viewer-aarch64-apple-darwin");
        fs::write(&asset, "#!/bin/sh\necho default-home-ok\n").expect("write fake binary");
        let sha = sha256_file(&asset);
        fs::write(
            rel_dir.join("SHA256SUMS"),
            format!("{sha}  file-viewer-aarch64-apple-darwin\n"),
        )
        .expect("write SHA256SUMS");

        let (stub_bin, _) = setup_stubs(
            temp.path(),
            "Darwin",
            "arm64",
            "https://github.com/smarzban/file-viewer/releases/tag/v1.19.0",
            &fixtures,
        );

        let out = Command::new("sh")
            .arg(install_sh())
            .env("PATH", path_with_prefix(&stub_bin))
            .env("HOME", &fake_home)
            .env_remove("FILE_VIEWER_INSTALL_DIR")
            .env_remove("FILE_VIEWER_VERSION")
            .output()
            .expect("run install.sh with default HOME");
        assert!(
            out.status.success(),
            "default HOME install failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let dest = fake_home.join(".local/bin/file-viewer");
        assert!(
            dest.is_file(),
            "must install to $HOME/.local/bin/file-viewer"
        );
        assert_eq!(
            fs::read_to_string(&dest).expect("read dest"),
            "#!/bin/sh\necho default-home-ok\n"
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("file-viewer setup rex"),
            "v1.19.0+ install should show `file-viewer setup rex` next step"
        );
    }

    #[test]
    fn install_sh_resolves_latest_verifies_sha256_and_installs_executable() {
        let temp = TempDir::new("latest");
        let fixtures = temp.path().join("fixtures");
        let rel_dir = fixtures.join("v1.19.0");
        fs::create_dir_all(&rel_dir).expect("create v1.19.0 dir");

        let asset = rel_dir.join("file-viewer-aarch64-apple-darwin");
        fs::write(&asset, "#!/bin/sh\necho installed-ok\n").expect("write fake binary");
        let sha = sha256_file(&asset);
        fs::write(
            rel_dir.join("SHA256SUMS"),
            format!("{sha}  file-viewer-aarch64-apple-darwin\n"),
        )
        .expect("write SHA256SUMS");

        let (stub_bin, curl_log) = setup_stubs(
            temp.path(),
            "Darwin",
            "arm64",
            "https://github.com/smarzban/file-viewer/releases/tag/v1.19.0",
            &fixtures,
        );
        let install_dir = temp.path().join("bin");

        // Pass a trailing slash to verify path normalization and PATH hint when absent from PATH.
        let out = Command::new("sh")
            .arg(install_sh())
            .env("PATH", path_with_prefix(&stub_bin))
            .env(
                "FILE_VIEWER_INSTALL_DIR",
                format!("{}/", install_dir.display()),
            )
            .env_remove("FILE_VIEWER_VERSION")
            .output()
            .expect("run install.sh");
        assert!(
            out.status.success(),
            "install.sh failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        let dest = install_dir.join("file-viewer");
        assert!(dest.is_file(), "installed binary missing");
        let mode = fs::metadata(&dest).expect("stat dest").permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "installed binary must be 0755");
        assert_eq!(
            fs::read_to_string(&dest).expect("read dest"),
            "#!/bin/sh\necho installed-ok\n"
        );

        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("is not on your PATH"),
            "should print PATH hint when install_dir is not on PATH:\n{stdout}"
        );
        assert!(
            stdout.contains(&format!(
                "Installed file-viewer v1.19.0 to {}",
                dest.display()
            )),
            "should print clean normalized install path:\n{stdout}"
        );
        let log = fs::read_to_string(&curl_log).expect("read curl log");
        assert!(log.contains("--proto =https"));
        assert!(log.contains("--tlsv1.2"));

        // Re-running with install_dir on PATH must omit the PATH hint.
        let path_with_install =
            format!("{}:{}", install_dir.display(), path_with_prefix(&stub_bin));
        let out2 = Command::new("sh")
            .arg(install_sh())
            .env("PATH", path_with_install)
            .env("FILE_VIEWER_INSTALL_DIR", &install_dir)
            .env_remove("FILE_VIEWER_VERSION")
            .output()
            .expect("re-run install.sh with install_dir on PATH");
        assert!(out2.status.success());
        assert!(
            !String::from_utf8_lossy(&out2.stdout).contains("is not on your PATH"),
            "must omit PATH hint when install_dir is already on PATH"
        );
    }

    #[test]
    fn install_sh_falls_back_to_legacy_asset_name_for_pre_rename_release() {
        let temp = TempDir::new("legacy");
        let fixtures = temp.path().join("fixtures");
        let rel_dir = fixtures.join("v1.18.0");
        fs::create_dir_all(&rel_dir).expect("create v1.18.0 dir");

        let asset = rel_dir.join("herdr-file-viewer-x86_64-unknown-linux-musl");
        fs::write(&asset, "#!/bin/sh\necho legacy-v1.18.0\n").expect("write legacy binary");
        let sha = sha256_file(&asset);
        // Include CRLF in SHA256SUMS to prove \r stripping works cleanly.
        fs::write(
            rel_dir.join("SHA256SUMS"),
            format!("{sha}  herdr-file-viewer-x86_64-unknown-linux-musl\r\n"),
        )
        .expect("write SHA256SUMS");

        let (stub_bin, _) = setup_stubs(temp.path(), "Linux", "x86_64", "", &fixtures);
        let install_dir = temp.path().join("bin");

        let out = Command::new("sh")
            .arg(install_sh())
            .env("PATH", path_with_prefix(&stub_bin))
            .env("FILE_VIEWER_VERSION", "v1.18.0")
            .env("FILE_VIEWER_INSTALL_DIR", &install_dir)
            .output()
            .expect("run install.sh against legacy v1.18.0");
        assert!(
            out.status.success(),
            "legacy fallback failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read_to_string(install_dir.join("file-viewer")).expect("read dest"),
            "#!/bin/sh\necho legacy-v1.18.0\n"
        );
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("file-viewer setup rex"),
            "pre-rename legacy release (<= v1.18.0) must not suggest `setup rex`"
        );
    }

    #[test]
    fn install_sh_rejects_checksum_mismatch_and_preserves_existing_binary() {
        let temp = TempDir::new("mismatch");
        let fixtures = temp.path().join("fixtures");
        let rel_dir = fixtures.join("v1.19.0");
        fs::create_dir_all(&rel_dir).expect("create v1.19.0 dir");

        fs::write(
            rel_dir.join("file-viewer-x86_64-apple-darwin"),
            "tampered-bytes",
        )
        .expect("write tampered binary");
        fs::write(
            rel_dir.join("SHA256SUMS"),
            format!("{}  file-viewer-x86_64-apple-darwin\n", "0".repeat(64)),
        )
        .expect("write SHA256SUMS");

        let (stub_bin, _) = setup_stubs(temp.path(), "Darwin", "x86_64", "", &fixtures);
        let install_dir = temp.path().join("bin");
        fs::create_dir_all(&install_dir).expect("create install_dir");
        let dest = install_dir.join("file-viewer");
        fs::write(&dest, "good-existing-binary").expect("seed existing binary");

        let out = Command::new("sh")
            .arg(install_sh())
            .env("PATH", path_with_prefix(&stub_bin))
            .env("FILE_VIEWER_VERSION", "v1.19.0")
            .env("FILE_VIEWER_INSTALL_DIR", &install_dir)
            .output()
            .expect("run install.sh");
        assert!(!out.status.success(), "mismatch must fail");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("checksum mismatch"),
            "stderr should report checksum mismatch: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read_to_string(&dest).expect("read existing binary"),
            "good-existing-binary",
            "existing installation must remain untouched"
        );
    }

    #[test]
    fn install_sh_rejects_duplicate_and_missing_checksums() {
        let temp = TempDir::new("badsums");
        let fixtures = temp.path().join("fixtures");
        let rel_dir = fixtures.join("v1.19.0");
        fs::create_dir_all(&rel_dir).expect("create v1.19.0 dir");

        let asset = rel_dir.join("file-viewer-aarch64-apple-darwin");
        fs::write(&asset, "bin-data").expect("write binary");
        let sha = sha256_file(&asset);
        let (stub_bin, _) = setup_stubs(temp.path(), "Darwin", "arm64", "", &fixtures);
        let install_dir = temp.path().join("bin");

        // Duplicate entry in SHA256SUMS
        fs::write(
            rel_dir.join("SHA256SUMS"),
            format!(
                "{sha}  file-viewer-aarch64-apple-darwin\n{sha}  file-viewer-aarch64-apple-darwin\n"
            ),
        )
        .expect("write duplicate SHA256SUMS");
        let dup = Command::new("sh")
            .arg(install_sh())
            .env("PATH", path_with_prefix(&stub_bin))
            .env("FILE_VIEWER_VERSION", "v1.19.0")
            .env("FILE_VIEWER_INSTALL_DIR", &install_dir)
            .output()
            .expect("run install.sh duplicate");
        assert!(!dup.status.success());
        assert!(String::from_utf8_lossy(&dup.stderr).contains("duplicate checksum"));

        // Missing entry in SHA256SUMS
        fs::write(
            rel_dir.join("SHA256SUMS"),
            format!("{sha}  file-viewer-x86_64-unknown-linux-musl\n"),
        )
        .expect("write missing SHA256SUMS");
        let missing = Command::new("sh")
            .arg(install_sh())
            .env("PATH", path_with_prefix(&stub_bin))
            .env("FILE_VIEWER_VERSION", "v1.19.0")
            .env("FILE_VIEWER_INSTALL_DIR", &install_dir)
            .output()
            .expect("run install.sh missing");
        assert!(!missing.status.success());
        assert!(String::from_utf8_lossy(&missing.stderr).contains("missing checksum"));
    }

    #[test]
    fn install_sh_refuses_unsafe_destinations_bad_versions_and_unsupported_arch() {
        let temp = TempDir::new("guards");
        let fixtures = temp.path().join("fixtures");
        fs::create_dir_all(&fixtures).expect("create fixtures");
        let (stub_bin, _) = setup_stubs(temp.path(), "Darwin", "arm64", "", &fixtures);

        // Symlink destination
        let sym_dir = temp.path().join("sym-bin");
        fs::create_dir_all(&sym_dir).expect("create sym-bin");
        let target = temp.path().join("brew-target");
        fs::write(&target, "brew").expect("write target");
        symlink(&target, sym_dir.join("file-viewer")).expect("create symlink");
        let out = Command::new("sh")
            .arg(install_sh())
            .env("PATH", path_with_prefix(&stub_bin))
            .env("FILE_VIEWER_VERSION", "v1.19.0")
            .env("FILE_VIEWER_INSTALL_DIR", &sym_dir)
            .output()
            .expect("run install.sh on symlink");
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("is a symlink"));

        // Directory destination
        let dir_dest = temp.path().join("dir-bin");
        fs::create_dir_all(dir_dest.join("file-viewer")).expect("create dir at dest");
        let out = Command::new("sh")
            .arg(install_sh())
            .env("PATH", path_with_prefix(&stub_bin))
            .env("FILE_VIEWER_VERSION", "v1.19.0")
            .env("FILE_VIEWER_INSTALL_DIR", &dir_dest)
            .output()
            .expect("run install.sh on directory");
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("is a directory"));

        // Relative install dir
        let out = Command::new("sh")
            .arg(install_sh())
            .env("PATH", path_with_prefix(&stub_bin))
            .env("FILE_VIEWER_VERSION", "v1.19.0")
            .env("FILE_VIEWER_INSTALL_DIR", "relative/bin")
            .output()
            .expect("run install.sh relative dir");
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("must be an absolute path"));

        // Colon in install dir
        let out = Command::new("sh")
            .arg(install_sh())
            .env("PATH", path_with_prefix(&stub_bin))
            .env("FILE_VIEWER_VERSION", "v1.19.0")
            .env("FILE_VIEWER_INSTALL_DIR", "/tmp/bad:dir")
            .output()
            .expect("run install.sh colon dir");
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("colon or newline"));

        // Invalid version tag
        let out = Command::new("sh")
            .arg(install_sh())
            .env("PATH", path_with_prefix(&stub_bin))
            .env("FILE_VIEWER_VERSION", "../main")
            .env("FILE_VIEWER_INSTALL_DIR", temp.path().join("ok-bin"))
            .output()
            .expect("run install.sh bad version");
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("public release tag"));

        // Unsupported platform (Linux/aarch64)
        let (arm_linux_stubs, _) = setup_stubs(temp.path(), "Linux", "aarch64", "", &fixtures);
        let out = Command::new("sh")
            .arg(install_sh())
            .env("PATH", path_with_prefix(&arm_linux_stubs))
            .env("FILE_VIEWER_VERSION", "v1.19.0")
            .env("FILE_VIEWER_INSTALL_DIR", temp.path().join("ok-bin"))
            .output()
            .expect("run install.sh unsupported platform");
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("cargo install --git"));
    }

    #[test]
    fn render_homebrew_formula_emits_valid_ruby_with_paired_blocks_and_install_names() {
        let temp = TempDir::new("formula");
        let sums = temp.path().join("SHA256SUMS");
        let sha_arm = "a".repeat(64);
        let sha_x64 = "b".repeat(64);
        let sha_linux = "c".repeat(64);
        let sha_win = "d".repeat(64);
        fs::write(
            &sums,
            format!(
                "{sha_arm}  file-viewer-aarch64-apple-darwin\r\n\
                 {sha_x64}  file-viewer-x86_64-apple-darwin\n\
                 {sha_linux} *file-viewer-x86_64-unknown-linux-musl\n\
                 {sha_win}  file-viewer-x86_64-pc-windows-msvc.exe\n"
            ),
        )
        .expect("write SHA256SUMS");

        let out = Command::new("sh")
            .arg(render_formula_sh())
            .args([
                "v1.19.0",
                &sums.display().to_string(),
                "smarzban/file-viewer",
            ])
            .output()
            .expect("run render-homebrew-formula.sh");
        assert!(
            out.status.success(),
            "render-homebrew-formula.sh failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let formula = String::from_utf8_lossy(&out.stdout);
        assert!(formula.contains("class FileViewer < Formula"));
        assert!(formula.contains(r#"version "1.19.0""#));

        // Assert each platform block pairs its exact asset URL with its exact SHA-256 so swapped
        // digests cannot slip past the test.
        let expected_arm_block = format!(
            "    on_arm do\n      url \"https://github.com/smarzban/file-viewer/releases/download/v1.19.0/file-viewer-aarch64-apple-darwin\", using: :nounzip\n      sha256 \"{sha_arm}\"\n    end"
        );
        let expected_intel_mac_block = format!(
            "    on_intel do\n      url \"https://github.com/smarzban/file-viewer/releases/download/v1.19.0/file-viewer-x86_64-apple-darwin\", using: :nounzip\n      sha256 \"{sha_x64}\"\n    end"
        );
        let expected_linux_block = format!(
            "  on_linux do\n    on_intel do\n      url \"https://github.com/smarzban/file-viewer/releases/download/v1.19.0/file-viewer-x86_64-unknown-linux-musl\", using: :nounzip\n      sha256 \"{sha_linux}\"\n    end\n  end"
        );
        assert!(
            formula.contains(&expected_arm_block),
            "missing exact macOS arm64 url+sha block:\n{formula}"
        );
        assert!(
            formula.contains(&expected_intel_mac_block),
            "missing exact macOS intel url+sha block:\n{formula}"
        );
        assert!(
            formula.contains(&expected_linux_block),
            "missing exact Linux intel url+sha block:\n{formula}"
        );

        // Assert `def install` maps each staged raw asset filename to `file-viewer`.
        assert!(
            formula.contains(
                "Hardware::CPU.arm? ? \"file-viewer-aarch64-apple-darwin\" : \"file-viewer-x86_64-apple-darwin\""
            ) && formula.contains("\"file-viewer-x86_64-unknown-linux-musl\"")
                && formula.contains("bin.install binary => \"file-viewer\""),
            "def install must map staged raw binaries to `file-viewer`:\n{formula}"
        );
        assert!(formula.contains("file-viewer setup rex"));

        if let Ok(ruby_check) = Command::new("ruby").arg("-v").output()
            && ruby_check.status.success()
        {
            let formula_path = temp.path().join("file-viewer.rb");
            fs::write(&formula_path, formula.as_bytes()).expect("write formula");
            let syntax = Command::new("ruby")
                .args(["-c", &formula_path.display().to_string()])
                .output()
                .expect("run ruby -c");
            assert!(
                syntax.status.success(),
                "generated formula failed ruby -c: {}",
                String::from_utf8_lossy(&syntax.stderr)
            );
        }
    }

    #[test]
    fn render_homebrew_formula_rejects_bad_inputs() {
        let temp = TempDir::new("formula-bad");
        let sums = temp.path().join("SHA256SUMS");
        let sha = "a".repeat(64);
        fs::write(&sums, format!("{sha}  file-viewer-aarch64-apple-darwin\n"))
            .expect("write incomplete SHA256SUMS");

        // Missing target checksum
        let missing = Command::new("sh")
            .arg(render_formula_sh())
            .args(["v1.19.0", &sums.display().to_string()])
            .output()
            .expect("run render-homebrew-formula.sh missing");
        assert!(!missing.status.success());
        assert!(String::from_utf8_lossy(&missing.stderr).contains("missing checksum"));

        // Invalid tag
        let bad_tag = Command::new("sh")
            .arg(render_formula_sh())
            .args(["1.19.0", &sums.display().to_string()])
            .output()
            .expect("run render-homebrew-formula.sh bad tag");
        assert!(!bad_tag.status.success());
        assert!(String::from_utf8_lossy(&bad_tag.stderr).contains("vX.Y.Z"));

        // Invalid repo slug (prevents Ruby string injection)
        let bad_repo = Command::new("sh")
            .arg(render_formula_sh())
            .args(["v1.19.0", &sums.display().to_string(), "smarzban/bad\"repo"])
            .output()
            .expect("run render-homebrew-formula.sh bad repo");
        assert!(!bad_repo.status.success());
        assert!(String::from_utf8_lossy(&bad_repo.stderr).contains("owner/name"));
    }
}

#[cfg(windows)]
mod windows_installers {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "fv-ps-installer-{label}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn install_ps1() -> PathBuf {
        repo_root().join("scripts/install.ps1")
    }

    /// Hex SHA-256 of a file via the built-in `certutil` (matches `tests/fetch_or_build.rs` and
    /// avoids `Get-FileHash` module-loading failures under restricted PowerShell policies).
    fn sha256_ps(path: &Path) -> String {
        let out = Command::new("certutil")
            .args(["-hashfile"])
            .arg(path)
            .arg("SHA256")
            .output()
            .expect("certutil is available on every Windows host");
        assert!(
            out.status.success(),
            "certutil -hashfile failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .find(|l| l.len() == 64 && l.bytes().all(|b| b.is_ascii_hexdigit()))
            .expect("certutil prints the 64-hex-char digest line")
            .to_lowercase()
    }

    #[derive(Clone, Copy)]
    enum RedirectShape {
        /// Windows PowerShell 5.1: `BaseResponse.ResponseUri`
        Ps51,
        /// PowerShell 7+: `BaseResponse.RequestMessage.RequestUri`
        Ps7,
    }

    fn run_with_mock_web(
        fixtures: &Path,
        latest_redirect: &str,
        redirect_shape: RedirectShape,
        install_dir: Option<&str>,
        local_appdata: Option<&Path>,
        version: Option<&str>,
    ) -> std::process::Output {
        let script_q = install_ps1().display().to_string().replace('\'', "''");
        let fixtures_q = fixtures.display().to_string().replace('\'', "''");
        let latest_q = latest_redirect.replace('\'', "''");
        let base_response = match redirect_shape {
            RedirectShape::Ps51 => {
                format!("[PSCustomObject]@{{ ResponseUri = [Uri]'{latest_q}' }}")
            }
            RedirectShape::Ps7 => format!(
                "[PSCustomObject]@{{ RequestMessage = [PSCustomObject]@{{ RequestUri = [Uri]'{latest_q}' }} }}"
            ),
        };
        // Note: `[CmdletBinding()]` supplies `-ErrorAction` automatically as a common parameter,
        // so do not declare an explicit `$ErrorAction` parameter in `param(...)`.
        let harness = format!(
            r#"
function Invoke-WebRequest {{
    [CmdletBinding()]
    param(
        [Parameter(Mandatory=$true)][string]$Uri,
        [string]$OutFile,
        [switch]$UseBasicParsing,
        [int]$MaximumRedirection
    )
    if ($Uri -eq 'https://github.com/smarzban/file-viewer/releases/latest') {{
        return [PSCustomObject]@{{
            BaseResponse = {base_response}
        }}
    }}
    $prefix = 'https://github.com/smarzban/file-viewer/releases/download/'
    if ($Uri.StartsWith($prefix)) {{
        $rel = $Uri.Substring($prefix.Length).Replace('/', '\')
        $src = Join-Path '{fixtures_q}' $rel
        if (Test-Path -LiteralPath $src) {{
            Copy-Item -LiteralPath $src -Destination $OutFile -Force
            return [PSCustomObject]@{{ StatusCode = 200 }}
        }}
    }}
    throw "404 Not Found: $Uri"
}}
try {{
    & '{script_q}'
    exit 0
}} catch {{
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}}
"#
        );
        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &harness,
        ]);
        match install_dir {
            Some(dir) => {
                cmd.env("FILE_VIEWER_INSTALL_DIR", dir);
            }
            None => {
                cmd.env_remove("FILE_VIEWER_INSTALL_DIR");
            }
        }
        if let Some(appdata) = local_appdata {
            cmd.env("LOCALAPPDATA", appdata);
        }
        match version {
            Some(v) => {
                cmd.env("FILE_VIEWER_VERSION", v);
            }
            None => {
                cmd.env_remove("FILE_VIEWER_VERSION");
            }
        }
        cmd.output().expect("run install.ps1 with mock web")
    }

    #[test]
    fn install_ps1_help_exits_zero_and_documents_env_vars() {
        let out = Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(install_ps1())
            .arg("-Help")
            .output()
            .expect("run install.ps1 -Help");
        assert!(
            out.status.success(),
            "install.ps1 -Help failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("FILE_VIEWER_VERSION"));
        assert!(stdout.contains("FILE_VIEWER_INSTALL_DIR"));
    }

    #[test]
    fn install_ps1_uses_default_localappdata_when_install_dir_unset_and_handles_ps7_redirect() {
        let temp = TempDir::new("default-appdata");
        let fixtures = temp.path().join("fixtures");
        let v19 = fixtures.join("v1.19.0");
        fs::create_dir_all(&v19).expect("create v1.19.0");
        let fake_appdata = temp.path().join("LocalAppData");
        fs::create_dir_all(&fake_appdata).expect("create fake LOCALAPPDATA");

        let bin19 = v19.join("file-viewer-x86_64-pc-windows-msvc.exe");
        fs::write(&bin19, b"MZ-ps7-default-appdata").expect("write v19");
        let sha19 = sha256_ps(&bin19);
        fs::write(
            v19.join("SHA256SUMS"),
            format!("{sha19}  file-viewer-x86_64-pc-windows-msvc.exe\n"),
        )
        .expect("write v19 sums");

        // Exercise both default LOCALAPPDATA path AND PowerShell 7 RequestMessage.RequestUri branch.
        let out = run_with_mock_web(
            &fixtures,
            "https://github.com/smarzban/file-viewer/releases/tag/v1.19.0",
            RedirectShape::Ps7,
            None,
            Some(&fake_appdata),
            None,
        );
        assert!(
            out.status.success(),
            "default LOCALAPPDATA + PS7 redirect failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let dest = fake_appdata.join("Programs\\file-viewer\\bin\\file-viewer.exe");
        assert_eq!(
            fs::read(&dest).expect("read default installed exe"),
            b"MZ-ps7-default-appdata"
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("file-viewer setup rex"),
            "v1.19.0+ install should show `file-viewer setup rex`"
        );
    }

    #[test]
    fn install_ps1_iex_keeps_caller_session_open_and_unmodified() {
        let temp = TempDir::new("iex-session");
        let script_q = install_ps1().display().to_string().replace('\'', "''");

        // Running via `Invoke-Expression` (the documented `irm ... | iex` path) on a bad version
        // must throw an exception instead of calling `exit 1` (which would close the caller's
        // interactive terminal), and must not leak `$ErrorActionPreference = 'Stop'` into caller.
        let harness = format!(
            r#"
$ErrorActionPreference = 'Continue'
$env:FILE_VIEWER_VERSION = '../bad'
$env:FILE_VIEWER_INSTALL_DIR = '{dir}'
$caught = ''
try {{
    Invoke-Expression (Get-Content -Raw -LiteralPath '{script_q}')
}} catch {{
    $caught = $_.Exception.Message
}}
$strictLeaked = 'no'
try {{ $null = $fvNeverDefinedVar }} catch {{ $strictLeaked = 'yes' }}
Write-Output "ALIVE=yes"
Write-Output "PREF=$ErrorActionPreference"
Write-Output "STRICT_LEAKED=$strictLeaked"
Write-Output "CAUGHT=$caught"
"#,
            dir = temp
                .path()
                .join("bin")
                .display()
                .to_string()
                .replace('\'', "''")
        );
        let out = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &harness,
            ])
            .output()
            .expect("run iex session-safety test");
        assert!(
            out.status.success(),
            "iex test process exited abnormally: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("ALIVE=yes"),
            "failure under iex must not terminate the caller's PowerShell session:\n{stdout}"
        );
        assert!(
            stdout.contains("PREF=Continue"),
            "iex must not leak ErrorActionPreference=Stop into caller session:\n{stdout}"
        );
        assert!(
            stdout.contains("STRICT_LEAKED=no"),
            "iex must not leak Set-StrictMode into caller session:\n{stdout}"
        );
        assert!(
            stdout.contains("public release tag"),
            "iex failure should surface clear error message:\n{stdout}"
        );
    }

    #[test]
    fn install_ps1_resolves_latest_verifies_sha256_and_supports_legacy_fallback() {
        let temp = TempDir::new("happy");
        let fixtures = temp.path().join("fixtures");
        let v19 = fixtures.join("v1.19.0");
        let v18 = fixtures.join("v1.18.0");
        fs::create_dir_all(&v19).expect("create v1.19.0");
        fs::create_dir_all(&v18).expect("create v1.18.0");

        let bin19 = v19.join("file-viewer-x86_64-pc-windows-msvc.exe");
        fs::write(&bin19, b"MZ-file-viewer-v1.19.0").expect("write v19");
        let sha19 = sha256_ps(&bin19);
        fs::write(
            v19.join("SHA256SUMS"),
            format!("{sha19}  file-viewer-x86_64-pc-windows-msvc.exe\n"),
        )
        .expect("write v19 sums");

        let install_dir = temp.path().join("bin");
        let out = run_with_mock_web(
            &fixtures,
            "https://github.com/smarzban/file-viewer/releases/tag/v1.19.0",
            RedirectShape::Ps51,
            Some(&install_dir.display().to_string()),
            None,
            None,
        );
        assert!(
            out.status.success(),
            "install.ps1 failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read(install_dir.join("file-viewer.exe")).expect("read installed exe"),
            b"MZ-file-viewer-v1.19.0"
        );

        // Legacy v1.18.0 fallback
        let bin18 = v18.join("herdr-file-viewer-x86_64-pc-windows-msvc.exe");
        fs::write(&bin18, b"MZ-legacy-v1.18.0").expect("write v18");
        let sha18 = sha256_ps(&bin18);
        fs::write(
            v18.join("SHA256SUMS"),
            format!("{sha18}  herdr-file-viewer-x86_64-pc-windows-msvc.exe\r\n"),
        )
        .expect("write v18 sums");

        let out18 = run_with_mock_web(
            &fixtures,
            "",
            RedirectShape::Ps51,
            Some(&install_dir.display().to_string()),
            None,
            Some("v1.18.0"),
        );
        assert!(
            out18.status.success(),
            "install.ps1 legacy fallback failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out18.stdout),
            String::from_utf8_lossy(&out18.stderr)
        );
        assert_eq!(
            fs::read(install_dir.join("file-viewer.exe")).expect("read legacy exe"),
            b"MZ-legacy-v1.18.0"
        );
        assert!(
            !String::from_utf8_lossy(&out18.stdout).contains("file-viewer setup rex"),
            "legacy v1.18.0 fallback must not suggest `setup rex`"
        );
    }

    #[test]
    fn install_ps1_rejects_mismatch_duplicate_and_missing_checksums() {
        let temp = TempDir::new("checksums");
        let fixtures = temp.path().join("fixtures");
        let v19 = fixtures.join("v1.19.0");
        fs::create_dir_all(&v19).expect("create v1.19.0");

        let bin = v19.join("file-viewer-x86_64-pc-windows-msvc.exe");
        fs::write(&bin, b"tampered").expect("write binary");
        let real_sha = sha256_ps(&bin);

        let install_dir = temp.path().join("bin");
        fs::create_dir_all(&install_dir).expect("create bin");
        let dest = install_dir.join("file-viewer.exe");
        fs::write(&dest, b"keep-existing").expect("seed existing");

        // 1. Mismatch
        fs::write(
            v19.join("SHA256SUMS"),
            format!(
                "{}  file-viewer-x86_64-pc-windows-msvc.exe\n",
                "0".repeat(64)
            ),
        )
        .expect("write bad sums");
        let out = run_with_mock_web(
            &fixtures,
            "",
            RedirectShape::Ps51,
            Some(&install_dir.display().to_string()),
            None,
            Some("v1.19.0"),
        );
        assert!(!out.status.success(), "mismatch must fail");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("checksum mismatch"),
            "stderr should mention checksum mismatch: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(fs::read(&dest).expect("read existing"), b"keep-existing");

        // 2. Duplicate checksum
        fs::write(
            v19.join("SHA256SUMS"),
            format!(
                "{real_sha}  file-viewer-x86_64-pc-windows-msvc.exe\n\
                 {real_sha}  file-viewer-x86_64-pc-windows-msvc.exe\n"
            ),
        )
        .expect("write duplicate sums");
        let dup = run_with_mock_web(
            &fixtures,
            "",
            RedirectShape::Ps51,
            Some(&install_dir.display().to_string()),
            None,
            Some("v1.19.0"),
        );
        assert!(!dup.status.success(), "duplicate checksum must fail");
        assert!(
            String::from_utf8_lossy(&dup.stderr).contains("duplicate checksum"),
            "stderr should mention duplicate checksum: {}",
            String::from_utf8_lossy(&dup.stderr)
        );

        // 3. Missing checksum
        fs::write(
            v19.join("SHA256SUMS"),
            format!("{real_sha}  file-viewer-aarch64-apple-darwin\n"),
        )
        .expect("write missing sums");
        let missing = run_with_mock_web(
            &fixtures,
            "",
            RedirectShape::Ps51,
            Some(&install_dir.display().to_string()),
            None,
            Some("v1.19.0"),
        );
        assert!(!missing.status.success(), "missing checksum must fail");
        assert!(
            String::from_utf8_lossy(&missing.stderr).contains("missing checksum"),
            "stderr should mention missing checksum: {}",
            String::from_utf8_lossy(&missing.stderr)
        );
        assert_eq!(fs::read(&dest).expect("read existing"), b"keep-existing");
    }

    #[test]
    fn install_ps1_refuses_symlink_directory_relative_path_and_bad_version() {
        let temp = TempDir::new("guards");
        let fixtures = temp.path().join("fixtures");
        fs::create_dir_all(&fixtures).expect("create fixtures");

        // ReparsePoint destination (symlink or junction — checked before PSIsContainer)
        let sym_bin = temp.path().join("sym-bin");
        fs::create_dir_all(&sym_bin).expect("create sym-bin");
        let target_dir = temp.path().join("target-dir");
        fs::create_dir_all(&target_dir).expect("create target-dir");
        let junction = sym_bin.join("file-viewer.exe");
        let mklink = Command::new("cmd.exe")
            .args([
                "/c",
                "mklink",
                "/J",
                &junction.display().to_string(),
                &target_dir.display().to_string(),
            ])
            .output()
            .expect("create NTFS junction reparse point");
        assert!(
            mklink.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&mklink.stderr)
        );
        let sym_out = run_with_mock_web(
            &fixtures,
            "",
            RedirectShape::Ps51,
            Some(&sym_bin.display().to_string()),
            None,
            Some("v1.19.0"),
        );
        assert!(!sym_out.status.success(), "reparse point must be refused");
        assert!(
            String::from_utf8_lossy(&sym_out.stderr).contains("is a symlink"),
            "stderr should mention symlink: {}",
            String::from_utf8_lossy(&sym_out.stderr)
        );

        // Directory at destination
        let dir_bin = temp.path().join("dir-bin");
        fs::create_dir_all(dir_bin.join("file-viewer.exe")).expect("create dir dest");
        let out = run_with_mock_web(
            &fixtures,
            "",
            RedirectShape::Ps51,
            Some(&dir_bin.display().to_string()),
            None,
            Some("v1.19.0"),
        );
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("is a directory"));

        // Relative install dir
        let out = run_with_mock_web(
            &fixtures,
            "",
            RedirectShape::Ps51,
            Some("relative\\bin"),
            None,
            Some("v1.19.0"),
        );
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("must be an absolute path"));

        // Bad version tag
        let out = run_with_mock_web(
            &fixtures,
            "",
            RedirectShape::Ps51,
            Some(&temp.path().join("ok-bin").display().to_string()),
            None,
            Some("../main"),
        );
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("public release tag"));
    }
}
