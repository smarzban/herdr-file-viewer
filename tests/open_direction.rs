//! Executable coverage for the config-to-launcher `open_direction` handoff.
//!
//! The pure config resolver and argv parser have unit coverage, but the feature only works when
//! the built binary reads `HERDR_PLUGIN_CONFIG_DIR`, prints a Herdr direction token, and each split
//! launcher carries that token into the final Herdr argv. These tests exercise that production
//! boundary with real launcher scripts and a recording Herdr stub.

mod common;

use common::TempDir;
use std::path::Path;
use std::process::{Command, Output};

fn query_direction(config_dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_file-viewer"))
        .arg("--open-direction")
        .env("HERDR_PLUGIN_CONFIG_DIR", config_dir)
        .output()
        .expect("run the built viewer's --open-direction query")
}

fn assert_direction(config_dir: &Path, expected: &str) {
    let output = query_direction(config_dir);
    assert!(
        output.status.success(),
        "direction query failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{expected}\n")
    );
    assert!(
        output.stderr.is_empty(),
        "direction query must be a quiet launcher contract: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn binary_open_direction_query_reads_the_injected_plugin_config_dir() {
    let temp = TempDir::new();
    let config_dir = temp.path().join("plugin-config");
    std::fs::create_dir_all(&config_dir).expect("create plugin config dir");

    for (configured, expected) in [("down", "down"), (" Bottom ", "down"), ("right", "right")] {
        std::fs::write(
            config_dir.join("config.toml"),
            format!("open_direction = {configured:?}\n"),
        )
        .expect("write config");
        assert_direction(&config_dir, expected);
    }
}

#[test]
fn binary_open_direction_query_falls_back_to_right_without_a_valid_config() {
    let temp = TempDir::new();
    let config_dir = temp.path().join("plugin-config");
    std::fs::create_dir_all(&config_dir).expect("create plugin config dir");

    // Missing config.
    assert_direction(&config_dir, "right");

    // Malformed config.
    std::fs::write(config_dir.join("config.toml"), "open_direction = [\n")
        .expect("write malformed config");
    assert_direction(&config_dir, "right");

    // A well-formed but unrecognized value.
    std::fs::write(
        config_dir.join("config.toml"),
        "open_direction = \"sideways\"\n",
    )
    .expect("write unrecognized config");
    assert_direction(&config_dir, "right");
}

#[cfg(unix)]
mod unix_launcher {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn executable(path: &Path) {
        let mut permissions = std::fs::metadata(path)
            .unwrap_or_else(|e| panic!("stat {}: {e}", path.display()))
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions)
            .unwrap_or_else(|e| panic!("chmod {}: {e}", path.display()));
    }

    fn run_launcher(
        config: Option<&str>,
        config_dir_fails: bool,
        panes_json: Option<&str>,
    ) -> (Output, String) {
        let temp = TempDir::new();
        let plugin_root = temp.path().join("plugin");
        let scripts_dir = plugin_root.join("scripts");
        let release_dir = plugin_root.join("target/release");
        let config_dir = temp.path().join("plugin-config");
        std::fs::create_dir_all(&scripts_dir).expect("create scripts dir");
        std::fs::create_dir_all(&release_dir).expect("create release dir");
        std::fs::create_dir_all(&config_dir).expect("create plugin config dir");

        let launcher = scripts_dir.join("open-file-viewer.sh");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/open-file-viewer.sh"),
            &launcher,
        )
        .expect("copy Unix launcher");
        executable(&launcher);

        let viewer = release_dir.join("file-viewer");
        std::fs::copy(env!("CARGO_BIN_EXE_file-viewer"), &viewer)
            .expect("copy built viewer into the launcher's expected layout");
        executable(&viewer);

        if let Some(contents) = config {
            std::fs::write(config_dir.join("config.toml"), contents).expect("write config");
        }

        let capture = temp.path().join("herdr-calls");
        let fake_herdr = temp.path().join("herdr-stub");
        std::fs::write(
            &fake_herdr,
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$HERDR_CAPTURE"
case "$1 $2" in
  "pane list")
    if [ -n "${HERDR_PANES_JSON:-}" ]; then printf '%s\n' "$HERDR_PANES_JSON"; fi
    ;;
  "plugin config-dir")
    if [ "${HERDR_CONFIG_DIR_FAIL:-0}" = 1 ]; then exit 1; fi
    printf '%s\n' "$HERDR_TEST_CONFIG_DIR"
    ;;
esac
exit 0
"#,
        )
        .expect("write Herdr stub");
        executable(&fake_herdr);

        let mut command = Command::new(&launcher);
        command
            .env("HERDR_BIN_PATH", &fake_herdr)
            .env("HERDR_CAPTURE", &capture)
            .env("HERDR_TEST_CONFIG_DIR", &config_dir)
            .env(
                "HERDR_CONFIG_DIR_FAIL",
                if config_dir_fails { "1" } else { "0" },
            )
            // Prove the action discovers the plugin config directory rather than inheriting it.
            .env_remove("HERDR_PLUGIN_CONFIG_DIR")
            // Keep a failed config-dir lookup away from the developer's real fallback config.
            .env("XDG_CONFIG_HOME", temp.path().join("empty-xdg"))
            .env("HOME", temp.path().join("empty-home"));
        if let Some(json) = panes_json {
            command.env("HERDR_PANES_JSON", json);
        } else {
            command.env_remove("HERDR_PANES_JSON");
        }

        let output = command.output().expect("run Unix split launcher");
        let calls = std::fs::read_to_string(&capture).unwrap_or_default();
        (output, calls)
    }

    fn assert_launcher_succeeded(output: &Output) {
        assert!(
            output.status.success(),
            "launcher failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn unix_open_path_discovers_config_and_passes_down_to_herdr() {
        let (output, calls) = run_launcher(Some("open_direction = \"down\"\n"), false, None);
        assert_launcher_succeeded(&output);
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            [
                "pane list",
                "plugin config-dir herdr-file-viewer",
                "plugin pane open --plugin herdr-file-viewer --entrypoint file-viewer --placement split --direction down --focus",
            ]
        );
    }

    #[test]
    fn unix_open_path_falls_back_to_right_when_config_dir_discovery_fails() {
        let (output, calls) = run_launcher(None, true, None);
        assert_launcher_succeeded(&output);
        let open = calls
            .lines()
            .find(|line| line.starts_with("plugin pane open "))
            .unwrap_or_else(|| panic!("launcher never opened a pane:\n{calls}"));
        assert!(
            open.contains("--direction right"),
            "failed config discovery must preserve the right split default: {open}"
        );
    }

    #[test]
    fn unix_focus_path_does_not_probe_open_direction() {
        let panes = r#"{"result":{"panes":[{"pane_id":"w1:p1","label":"Terminal","focused":true,"tab_id":"w1:t1"},{"pane_id":"w1:p2","label":"Files","focused":false,"tab_id":"w1:t1"}]}}"#;
        let (output, calls) = run_launcher(Some("open_direction = \"down\"\n"), false, Some(panes));
        assert_launcher_succeeded(&output);
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            ["pane list", "pane zoom w1:p2 --on", "pane zoom w1:p2 --off"]
        );
        assert!(
            !calls.contains("plugin config-dir") && !calls.contains("plugin pane open"),
            "FOCUS must not perform OPEN-only config or pane work:\n{calls}"
        );
    }

    #[test]
    fn unix_tab_launcher_uses_renamed_binary_to_focus_existing_viewer_tab() {
        let temp = TempDir::new();
        let plugin_root = temp.path().join("plugin");
        let scripts_dir = plugin_root.join("scripts");
        let release_dir = plugin_root.join("target/release");
        let repo_dir = temp.path().join("repo");
        std::fs::create_dir_all(&scripts_dir).expect("create scripts dir");
        std::fs::create_dir_all(&release_dir).expect("create release dir");
        std::fs::create_dir_all(&repo_dir).expect("create repo dir");

        let launcher = scripts_dir.join("open-file-viewer-tab.sh");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/open-file-viewer-tab.sh"),
            &launcher,
        )
        .expect("copy Unix tab launcher");
        executable(&launcher);

        // Install ONLY the renamed `file-viewer` binary — if the script still looked for
        // `herdr-file-viewer`, `-x` would fail and it would open a duplicate tab instead of
        // switching to `w1:t2`.
        let viewer = release_dir.join("file-viewer");
        std::fs::copy(env!("CARGO_BIN_EXE_file-viewer"), &viewer)
            .expect("copy built viewer into the launcher's expected layout");
        executable(&viewer);

        let repo_str = repo_dir.to_string_lossy();
        let panes = format!(
            r#"{{"result":{{"panes":[{{"pane_id":"w1:p1","label":"Terminal","focused":true,"tab_id":"w1:t1","workspace_id":"w1","cwd":"{repo_str}"}},{{"pane_id":"w1:p2","label":"Files","focused":false,"tab_id":"w1:t2","workspace_id":"w1","cwd":"{repo_str}"}}]}}}}"#
        );
        let capture = temp.path().join("herdr-calls");
        let fake_herdr = temp.path().join("herdr-stub");
        std::fs::write(
            &fake_herdr,
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$HERDR_CAPTURE"
if [ "$1 $2" = "pane list" ]; then
  printf '%s\n' "$HERDR_PANES_JSON"
fi
exit 0
"#,
        )
        .expect("write Herdr stub");
        executable(&fake_herdr);

        let output = Command::new(&launcher)
            .env("HERDR_BIN_PATH", &fake_herdr)
            .env("HERDR_CAPTURE", &capture)
            .env("HERDR_PANES_JSON", panes)
            .output()
            .expect("run Unix tab launcher");
        assert_launcher_succeeded(&output);
        let calls = std::fs::read_to_string(&capture).expect("read recorded calls");
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            ["pane list", "tab focus w1:t2"],
            "tab launcher must run `file-viewer --launch-decision-tab` and focus existing tab:\n{calls}"
        );
    }
}

#[cfg(windows)]
mod windows_launcher {
    use super::*;

    #[test]
    fn powershell_open_path_discovers_config_and_passes_down_to_herdr() {
        let temp = TempDir::new();
        let plugin_root = temp.path().join("plugin");
        let scripts_dir = plugin_root.join("scripts");
        let release_dir = plugin_root.join("target/release");
        let config_dir = temp.path().join("plugin-config");
        std::fs::create_dir_all(&scripts_dir).expect("create scripts dir");
        std::fs::create_dir_all(&release_dir).expect("create release dir");
        std::fs::create_dir_all(&config_dir).expect("create plugin config dir");

        let launcher = scripts_dir.join("open-file-viewer.ps1");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/open-file-viewer.ps1"),
            &launcher,
        )
        .expect("copy PowerShell launcher");
        std::fs::copy(
            env!("CARGO_BIN_EXE_file-viewer"),
            release_dir.join("file-viewer.exe"),
        )
        .expect("copy built viewer into the launcher's expected layout");
        std::fs::write(
            config_dir.join("config.toml"),
            "open_direction = \"down\"\n",
        )
        .expect("write config");

        let capture = temp.path().join("herdr-calls.txt");
        let panes_file = temp.path().join("panes.json");
        let fake_herdr = temp.path().join("herdr-stub.cmd");
        std::fs::write(
            &fake_herdr,
            concat!(
                "@echo off\r\n",
                "echo %*>>\"%HERDR_CAPTURE%\"\r\n",
                "if \"%1 %2\"==\"pane list\" goto pane_list\r\n",
                "if \"%1 %2\"==\"plugin config-dir\" goto config_dir\r\n",
                "if \"%1 %2\"==\"pane split\" echo {\"pane_id\":\"w1:p2\"}\r\n",
                "exit /b 0\r\n",
                ":pane_list\r\n",
                "if exist \"%HERDR_PANES_FILE%\" type \"%HERDR_PANES_FILE%\"\r\n",
                "exit /b 0\r\n",
                ":config_dir\r\n",
                "echo %HERDR_TEST_CONFIG_DIR%\r\n",
                "exit /b 0\r\n",
            ),
        )
        .expect("write Herdr cmd stub");

        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&launcher)
            .env("HERDR_BIN_PATH", &fake_herdr)
            .env("HERDR_CAPTURE", &capture)
            .env("HERDR_TEST_CONFIG_DIR", &config_dir)
            .env("HERDR_PANES_FILE", temp.path().join("absent.json"))
            .env_remove("HERDR_PLUGIN_CONFIG_DIR")
            .env("USERPROFILE", temp.path().join("empty-profile"))
            .output()
            .expect("run PowerShell split launcher");
        assert!(
            output.status.success(),
            "PowerShell launcher failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let calls = std::fs::read_to_string(&capture).expect("read recorded Herdr calls");
        assert!(
            calls
                .lines()
                .any(|line| line == "plugin config-dir herdr-file-viewer"),
            "launcher must discover the plugin config directory:\n{calls}"
        );
        let split = calls
            .lines()
            .find(|line| line.starts_with("pane split "))
            .unwrap_or_else(|| panic!("launcher never split a pane:\n{calls}"));
        assert!(
            split.contains("--direction down"),
            "launcher must pass the configured direction to Herdr: {split}"
        );
        assert!(
            split.contains("--env") && split.contains("HERDR_PLUGIN_CONFIG_DIR="),
            "launcher must pass the discovered config directory to the viewer pane: {split}"
        );

        // FOCUS path: an unfocused Files pane in the current tab must focus via zoom --on/--off
        // instead of opening a duplicate split (exercises the edited `--launch-decision` pipeline).
        let _ = std::fs::remove_file(&capture);
        std::fs::write(
            &panes_file,
            "{\"result\":{\"panes\":[{\"pane_id\":\"w1:p1\",\"label\":\"Terminal\",\"focused\":true,\"tab_id\":\"w1:t1\"},{\"pane_id\":\"w1:p2\",\"label\":\"Files\",\"focused\":false,\"tab_id\":\"w1:t1\"}]}}\r\n",
        )
        .expect("write panes fixture for focus");
        let focus_out = Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&launcher)
            .env("HERDR_BIN_PATH", &fake_herdr)
            .env("HERDR_CAPTURE", &capture)
            .env("HERDR_TEST_CONFIG_DIR", &config_dir)
            .env("HERDR_PANES_FILE", &panes_file)
            .env_remove("HERDR_PLUGIN_CONFIG_DIR")
            .output()
            .expect("run PowerShell split launcher (focus)");
        assert!(
            focus_out.status.success(),
            "PowerShell split launcher (focus) failed: stdout={} stderr={}",
            String::from_utf8_lossy(&focus_out.stdout),
            String::from_utf8_lossy(&focus_out.stderr)
        );
        let focus_calls = std::fs::read_to_string(&capture).expect("read focus calls");
        if !(focus_calls
            .lines()
            .any(|l| l.trim() == "pane zoom w1:p2 --on")
            && focus_calls
                .lines()
                .any(|l| l.trim() == "pane zoom w1:p2 --off"))
        {
            let direct_rust = (|| -> String {
                let raw = std::fs::read(&panes_file).unwrap_or_default();
                let mut child = match Command::new(release_dir.join("file-viewer.exe"))
                    .arg("--launch-decision")
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                {
                    Ok(c) => c,
                    Err(e) => return format!("spawn_err={e}"),
                };
                use std::io::Write as _;
                let _ = child.stdin.take().unwrap().write_all(&raw);
                match child.wait_with_output() {
                    Ok(o) => format!(
                        "ec={:?} out={:?} err={:?}",
                        o.status.code(),
                        String::from_utf8_lossy(&o.stdout),
                        String::from_utf8_lossy(&o.stderr)
                    ),
                    Err(e) => format!("wait_err={e}"),
                }
            })();
            let diag_out = temp.path().join("diag-startproc-out.txt");
            let diag_script = concat!(
                "$ErrorActionPreference = 'Stop'; ",
                "$Utf8NoBom = New-Object System.Text.UTF8Encoding($false); ",
                "$p = & $env:HERDR_BIN_PATH pane list 2>$null; ",
                "$txt = ($p -join \"`n\"); ",
                "$cmdFile = try { ",
                "  $o = (& cmd.exe /c \"$env:DIAG_VIEWER --launch-decision < $env:HERDR_PANES_FILE\" | Out-String).Trim(); ",
                "  \"$($LASTEXITCODE)/$o\" ",
                "} catch { \"ERR/$_\" }; ",
                "$cmdPipe = try { ",
                "  $o = (& cmd.exe /c \"type $env:HERDR_PANES_FILE | $env:DIAG_VIEWER --launch-decision\" | Out-String).Trim(); ",
                "  \"$($LASTEXITCODE)/$o\" ",
                "} catch { \"ERR/$_\" }; ",
                "$spRes = try { ",
                "  $sp = Start-Process -FilePath $env:DIAG_VIEWER -ArgumentList '--launch-decision' -RedirectStandardInput $env:HERDR_PANES_FILE -RedirectStandardOutput $env:DIAG_OUT -NoNewWindow -Wait -PassThru; ",
                "  $o = [System.IO.File]::ReadAllText($env:DIAG_OUT, $Utf8NoBom).Trim(); ",
                "  \"$($sp.ExitCode)/$o\" ",
                "} catch { \"ERR/$_\" }; ",
                "$psi3 = New-Object System.Diagnostics.ProcessStartInfo; ",
                "$psi3.FileName = $env:DIAG_VIEWER; ",
                "$psi3.Arguments = '--launch-decision'; ",
                "$psi3.UseShellExecute = $false; ",
                "$psi3.RedirectStandardInput = $true; ",
                "$psi3.RedirectStandardOutput = $true; ",
                "$psi3.StandardOutputEncoding = $Utf8NoBom; ",
                "$pr3 = [System.Diagnostics.Process]::Start($psi3); ",
                "$b3 = $Utf8NoBom.GetBytes($txt + \"`r`n\"); ",
                "$pr3.StandardInput.BaseStream.Write($b3, 0, $b3.Length); ",
                "$pr3.StandardInput.BaseStream.Flush(); ",
                "$pr3.StandardInput.BaseStream.Close(); ",
                "$o3 = $pr3.StandardOutput.ReadToEnd().Trim(); ",
                "$pr3.WaitForExit(); ",
                "\"CMD_FILE=$cmdFile CMD_PIPE=$cmdPipe START_PROC=$spRes CRLF_BS=$($pr3.ExitCode)/$o3\""
            );
            let diag = Command::new("powershell.exe")
                .args(["-NoProfile", "-Command", diag_script])
                .env("HERDR_BIN_PATH", &fake_herdr)
                .env("HERDR_CAPTURE", &capture)
                .env("HERDR_PANES_FILE", &panes_file)
                .env("DIAG_VIEWER", release_dir.join("file-viewer.exe"))
                .env("DIAG_OUT", &diag_out)
                .output()
                .ok()
                .map(|o| {
                    format!(
                        "diag_stdout={} diag_stderr={}",
                        String::from_utf8_lossy(&o.stdout),
                        String::from_utf8_lossy(&o.stderr)
                    )
                })
                .unwrap_or_default();
            let diag_piped_stdin = (|| -> String {
                let mut child = match Command::new("powershell.exe")
                    .args([
                        "-NoProfile",
                        "-Command",
                        "$u = New-Object System.Text.UTF8Encoding($false); $t = [System.IO.File]::ReadAllText($env:HERDR_PANES_FILE, $u); $OutputEncoding = $u; ($t | & $env:DIAG_VIEWER --launch-decision | Out-String).Trim()",
                    ])
                    .env("HERDR_PANES_FILE", &panes_file)
                    .env("DIAG_VIEWER", release_dir.join("file-viewer.exe"))
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                {
                    Ok(c) => c,
                    Err(e) => return format!("spawn_err={e}"),
                };
                drop(child.stdin.take());
                match child.wait_with_output() {
                    Ok(o) => format!(
                        "ec={:?} out={:?} err={:?}",
                        o.status.code(),
                        String::from_utf8_lossy(&o.stdout),
                        String::from_utf8_lossy(&o.stderr)
                    ),
                    Err(e) => format!("wait_err={e}"),
                }
            })();
            panic!(
                "Windows split launcher must focus existing Files pane w1:p2 (direct_rust={direct_rust} piped_ps={diag_piped_stdin} {diag}):\n{focus_calls}"
            );
        }
        assert!(
            !focus_calls.contains("pane split"),
            "Windows split launcher must not open a duplicate split when focusing:\n{focus_calls}"
        );
    }

    #[test]
    fn powershell_tab_launcher_uses_renamed_binary_for_open_and_switchtab() {
        let temp = TempDir::new();
        let plugin_root = temp.path().join("plugin");
        let scripts_dir = plugin_root.join("scripts");
        let release_dir = plugin_root.join("target/release");
        let config_dir = temp.path().join("plugin-config");
        let repo_dir = temp.path().join("repo");
        std::fs::create_dir_all(&scripts_dir).expect("create scripts dir");
        std::fs::create_dir_all(&release_dir).expect("create release dir");
        std::fs::create_dir_all(&config_dir).expect("create plugin config dir");
        std::fs::create_dir_all(&repo_dir).expect("create repo dir");

        let launcher = scripts_dir.join("open-file-viewer-tab.ps1");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/open-file-viewer-tab.ps1"),
            &launcher,
        )
        .expect("copy PowerShell tab launcher");
        std::fs::copy(
            env!("CARGO_BIN_EXE_file-viewer"),
            release_dir.join("file-viewer.exe"),
        )
        .expect("copy built viewer into the launcher's expected layout");

        let capture = temp.path().join("herdr-calls.txt");
        let panes_file = temp.path().join("panes.json");
        let fake_herdr = temp.path().join("herdr-stub.cmd");
        // Write CRLF line endings with `goto` labels (no LF-only parenthesized blocks, which
        // cmd.exe can misparse and exit non-zero on, causing open-file-viewer-tab.ps1's
        // `$LASTEXITCODE -ne 0` guard to discard `pane list`).
        std::fs::write(
            &fake_herdr,
            concat!(
                "@echo off\r\n",
                "echo %*>>\"%HERDR_CAPTURE%\"\r\n",
                "if \"%1 %2\"==\"pane list\" goto pane_list\r\n",
                "if \"%1 %2\"==\"plugin config-dir\" goto config_dir\r\n",
                "if \"%1 %2\"==\"tab create\" echo {\"pane_id\":\"w1:p2\"}\r\n",
                "exit /b 0\r\n",
                ":pane_list\r\n",
                "if exist \"%HERDR_PANES_FILE%\" type \"%HERDR_PANES_FILE%\"\r\n",
                "exit /b 0\r\n",
                ":config_dir\r\n",
                "echo %HERDR_TEST_CONFIG_DIR%\r\n",
                "exit /b 0\r\n",
            ),
        )
        .expect("write Herdr cmd stub");

        // 1. OPEN path (no existing viewer tab) must launch `file-viewer.exe`.
        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&launcher)
            .env("HERDR_BIN_PATH", &fake_herdr)
            .env("HERDR_CAPTURE", &capture)
            .env("HERDR_TEST_CONFIG_DIR", &config_dir)
            .env("HERDR_PANES_FILE", temp.path().join("absent.json"))
            .env_remove("HERDR_PLUGIN_CONFIG_DIR")
            .output()
            .expect("run PowerShell tab launcher (open)");
        assert!(
            output.status.success(),
            "PowerShell tab launcher failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let calls = std::fs::read_to_string(&capture).expect("read recorded calls");
        assert!(
            calls.contains("file-viewer.exe"),
            "Windows tab launcher must launch file-viewer.exe:\n{calls}"
        );

        // 2. SWITCHTAB path (existing `Files` tab on the same root) must invoke `file-viewer.exe
        //    --launch-decision-tab` and focus `w1:t2` instead of opening a duplicate tab.
        let _ = std::fs::remove_file(&capture);
        let repo_json = repo_dir.to_string_lossy().replace('\\', "\\\\");
        let panes = format!(
            "{{\"result\":{{\"panes\":[{{\"pane_id\":\"w1:p1\",\"label\":\"Terminal\",\"focused\":true,\"tab_id\":\"w1:t1\",\"workspace_id\":\"w1\",\"cwd\":\"{repo_json}\"}},{{\"pane_id\":\"w1:p2\",\"label\":\"Files\",\"focused\":false,\"tab_id\":\"w1:t2\",\"workspace_id\":\"w1\",\"cwd\":\"{repo_json}\"}}]}}}} \r\n"
        );
        std::fs::write(&panes_file, &panes).expect("write panes fixture");

        // Sanity-check the binary decision directly before going through PowerShell so any
        // binary-side mismatch surfaces with its exact output.
        let mut child = Command::new(release_dir.join("file-viewer.exe"))
            .arg("--launch-decision-tab")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn file-viewer.exe --launch-decision-tab");
        use std::io::Write as _;
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(panes.as_bytes())
            .expect("write panes to stdin");
        let direct = child.wait_with_output().expect("wait for file-viewer.exe");
        assert!(
            direct.status.success(),
            "direct --launch-decision-tab failed: stderr={}",
            String::from_utf8_lossy(&direct.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&direct.stdout).trim(),
            "SWITCHTAB w1:t2",
            "direct --launch-decision-tab output mismatch"
        );

        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&launcher)
            .env("HERDR_BIN_PATH", &fake_herdr)
            .env("HERDR_CAPTURE", &capture)
            .env("HERDR_TEST_CONFIG_DIR", &config_dir)
            .env("HERDR_PANES_FILE", &panes_file)
            .env_remove("HERDR_PLUGIN_CONFIG_DIR")
            .output()
            .expect("run PowerShell tab launcher (switchtab)");
        assert!(
            output.status.success(),
            "PowerShell tab launcher (switchtab) failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let switch_calls = std::fs::read_to_string(&capture).expect("read switchtab calls");
        assert!(
            switch_calls.lines().any(|l| l.trim() == "tab focus w1:t2"),
            "Windows tab launcher must focus existing Files tab w1:t2 (stdout={} stderr={}):\n{switch_calls}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !switch_calls.contains("tab create"),
            "Windows tab launcher must not open a duplicate tab when switching:\n{switch_calls}"
        );
    }
}
