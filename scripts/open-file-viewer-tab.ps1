# open-file-viewer-tab.ps1 -- Windows sibling of scripts/open-file-viewer-tab.sh.
#
# Idempotent launcher for the file viewer in its own TAB -- used by the `open-file-viewer-tab-windows`
# action and a herdr keybinding (e.g. `prefix+shift+f`). "Open-or-switch, toggle on repeat",
# scoped across the tabs of the CURRENT WORKSPACE:
#   - no Files pane in this workspace         -> open the viewer in a new tab (focused)
#   - a Files pane showing the focused root
#     in another tab of this workspace        -> switch to that tab (no duplicate viewer)
#   - a Files pane is in the current tab,
#     but not focused                         -> focus it in place
#   - the focused pane IS the Files pane      -> close it ("toggle off"; herdr auto-closes the
#                                               now-empty tab -- verified)
# A viewer open in a DIFFERENT workspace is left alone and a fresh one opens here (never switches
# you across workspaces).
#
# Sibling of scripts/open-file-viewer.ps1 (the split-pane variant) -- see its header for WHY the
# Windows launchers spawn the viewer by ABSOLUTE path (`tab create` + `pane run`) instead of
# `plugin pane open --entrypoint`: herdr can't spawn the manifest's relative pane command on Windows
# (CreateProcessW resolves a relative program against herdr's own dir), and stores the plugin root
# as a `\\?\` verbatim path. The OPEN/SWITCHTAB/FOCUS/CLOSE decision is computed in-process by the
# viewer binary (`--launch-decision-tab`, fed `pane list` JSON on stdin) and is unit-tested
# (src/launch.rs). Any failure degrades to OPEN (a fresh viewer tab).

$ErrorActionPreference = 'Continue'

# PowerShell 5.1 otherwise decodes herdr's UTF-8 JSON with the legacy console code page;
# non-ASCII pane titles or paths can corrupt the JSON and trigger the plugin-root fallback.
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
try { [Console]::OutputEncoding = $Utf8NoBom } catch {}
$OutputEncoding = $Utf8NoBom

$HerdrBin = if ($env:HERDR_BIN_PATH) { $env:HERDR_BIN_PATH } else { 'herdr' }

function Strip-Verbatim([string]$p) {
    if ($p -and $p.StartsWith('\\?\')) { return $p.Substring(4) }
    return $p
}
$PluginRoot = Strip-Verbatim (Split-Path -Parent $PSScriptRoot)
$ViewerBin = Join-Path $PluginRoot 'target\release\file-viewer.exe'

# Root the tree at the focused pane's cwd (the user's work pane). `pane list` prints JSON by default.
function Get-UserCwd {
    try {
        $focused = (& $HerdrBin pane list | ConvertFrom-Json).result.panes |
            Where-Object { $_.focused } | Select-Object -First 1
        if ($focused -and $focused.cwd) { return Strip-Verbatim $focused.cwd }
    } catch {}
    return $PluginRoot
}

function Get-PaneId([string]$json) {
    return ([regex]'"pane_id":"([^"]+)"').Match($json).Groups[1].Value
}

# The plugin's config directory, to pass as HERDR_PLUGIN_CONFIG_DIR. herdr injects that variable
# only into a pane IT spawns from the manifest, and these launchers spawn the viewer themselves
# (see the note at the top). Without it the viewer falls back to $XDG_CONFIG_HOME / $HOME, neither
# of which Windows sets, lands on a RELATIVE path, and refuses to read it — so config.toml was
# silently ignored on Windows. Empty on failure: the launch proceeds with built-in defaults.
function Get-ConfigDir {
    try {
        $d = (& $HerdrBin plugin config-dir herdr-file-viewer | Out-String).Trim()
        if ($d) { return Strip-Verbatim $d }
    } catch {}
    return ''
}

function Open-Tab {
    $cwd = Get-UserCwd
    # `tab create` makes a new tab with a shell pane (its `root_pane`); run the viewer into it by
    # absolute path and label the pane "Files" so a later launch-decision recognises it.
    $createArgs = @('tab', 'create', '--cwd', $cwd, '--label', 'Files', '--focus')
    $cfg = Get-ConfigDir
    if ($cfg) { $createArgs += @('--env', "HERDR_PLUGIN_CONFIG_DIR=$cfg") }
    $out = (& $HerdrBin @createArgs | Out-String)
    $np = Get-PaneId $out
    if ($np) {
        # Call operator + quoted absolute path so a spaced install path still launches — see
        # open-file-viewer.ps1's Open-Pane for the full why. (GH #58 — confirmed live on Windows.)
        & $HerdrBin pane run $np "& \`"$ViewerBin\`""
        & $HerdrBin pane rename $np Files *> $null
    }
    exit 0
}

function Get-LaunchDecisionTab([string]$Json) {
    # PowerShell 5.1 (.NET Framework 4.8) pipe redirection into file-viewer.exe yields an empty
    # stdin read when the launcher runs headless (as under herdr); file redirection via
    # Start-Process delivers the UTF-8 JSON reliably (verified on Windows CI).
    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ('fv-launch-' + [System.Guid]::NewGuid().ToString('N'))
    $createdDir = $false
    $sp = $null
    try {
        [void](New-Item -ItemType Directory -Path $tmpDir -ErrorAction Stop)
        $createdDir = $true
        $inFile = Join-Path $tmpDir 'in.json'
        $outFile = Join-Path $tmpDir 'out.txt'
        $errFile = Join-Path $tmpDir 'err.txt'
        $fs = [System.IO.File]::Open($inFile, [System.IO.FileMode]::CreateNew, [System.IO.FileAccess]::Write, [System.IO.FileShare]::None)
        try {
            $bytes = $Utf8NoBom.GetBytes($Json)
            $fs.Write($bytes, 0, $bytes.Length)
        } finally {
            $fs.Dispose()
        }
        $spArgs = @{
            FilePath               = $ViewerBin
            ArgumentList           = @('--launch-decision-tab')
            RedirectStandardInput  = $inFile
            RedirectStandardOutput = $outFile
            RedirectStandardError  = $errFile
            NoNewWindow            = $true
            Wait                   = $true
            PassThru               = $true
        }
        $sp = Start-Process @spArgs
        if ($sp -and $sp.ExitCode -eq 0 -and (Test-Path -LiteralPath $outFile)) {
            $out = [System.IO.File]::ReadAllText($outFile, $Utf8NoBom).Trim()
            if ($out) { return $out }
        }
    } catch {} finally {
        if ($sp) { $sp.Dispose() }
        if ($createdDir -and (Test-Path -LiteralPath $tmpDir)) {
            Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
    return 'OPEN'
}

$Decision = 'OPEN'
if (Test-Path $ViewerBin) {
    $panes = & $HerdrBin pane list 2>$null
    if ($LASTEXITCODE -ne 0) { $panes = $null }
    if ($panes) {
        $panesText = ($panes -join "`n")
        $Decision = Get-LaunchDecisionTab $panesText
    }
}

if ($Decision -like 'SWITCHTAB *') {
    $TabId = $Decision.Substring(10)
    # If the target tab vanished between the pane-list snapshot and now (a race -- the viewer
    # tab was closed in between), fall back to opening a fresh viewer tab rather than leaving the
    # keypress a silent no-op.
    & $HerdrBin tab focus $TabId
    if ($LASTEXITCODE -ne 0) { Open-Tab } else { exit 0 }
} elseif ($Decision -like 'FOCUS *') {
    $PaneId = $Decision.Substring(6)
    & $HerdrBin pane zoom $PaneId --on *> $null
    & $HerdrBin pane zoom $PaneId --off
    exit $LASTEXITCODE
} elseif ($Decision -like 'CLOSE *') {
    $PaneId = $Decision.Substring(6)
    & $HerdrBin pane close $PaneId
    exit $LASTEXITCODE
} else {
    Open-Tab
}
