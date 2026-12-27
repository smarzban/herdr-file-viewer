# Install a published file-viewer release on Windows (zero Rust required, PowerShell 5.1+).
#
# Usage:
#   irm https://raw.githubusercontent.com/smarzban/file-viewer/main/scripts/install.ps1 | iex
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/install.ps1 [-Help]
#
# Environment:
#   FILE_VIEWER_VERSION=vX.Y.Z      Pin a specific release tag (default: latest stable release)
#   FILE_VIEWER_INSTALL_DIR=<path>  Absolute install directory (default: %LOCALAPPDATA%\Programs\file-viewer\bin)

param(
    [switch]$Help
)

# Run in a child script-block scope so `$ErrorActionPreference`, `Set-StrictMode`, and helper
# definitions never leak into an interactive session when invoked via `irm ... | iex`, and throw
# rather than calling `exit` so a failure returns to the prompt instead of closing the window.
& {
    param([bool]$ShowHelp)

    $ErrorActionPreference = 'Stop'
    Set-StrictMode -Version 2.0

    if ($ShowHelp) {
        @'
Usage:
  irm https://raw.githubusercontent.com/smarzban/file-viewer/main/scripts/install.ps1 | iex
  powershell -NoProfile -ExecutionPolicy Bypass -File install.ps1 [-Help]

Environment:
  FILE_VIEWER_VERSION       Install a specific public release tag such as v1.19.0 (default: latest stable release)
  FILE_VIEWER_INSTALL_DIR   Absolute install directory (default: %LOCALAPPDATA%\Programs\file-viewer\bin)
'@ | Write-Output
        return
    }

    function Fail([string]$Message) {
        throw "file-viewer install: $Message"
    }

    function Get-FvSha256Hex([string]$Path) {
        try {
            return (Get-FileHash -Algorithm SHA256 -LiteralPath $Path -ErrorAction Stop).Hash.ToLowerInvariant()
        } catch {
            try {
                $out = & certutil -hashfile $Path SHA256 2>$null
            } catch {
                return $null
            }
            if ($LASTEXITCODE -ne 0 -or -not $out) { return $null }
            $hashLine = $out | Where-Object { $_.Trim() -match '^[0-9a-fA-F]{64}$' } | Select-Object -First 1
            if ($hashLine) { return $hashLine.Trim().ToLowerInvariant() }
            return $null
        }
    }

    $Arch = $env:PROCESSOR_ARCHITECTURE
    if ($Arch -ne 'AMD64') {
        Fail "no prebuilt binary for Windows/$Arch (v1 supports x86_64/AMD64; build from source with: cargo install --git https://github.com/smarzban/file-viewer)"
    }
    $Triple = 'x86_64-pc-windows-msvc'
    $RepoUrl = 'https://github.com/smarzban/file-viewer'

    function Assert-HttpsUri([string]$Url) {
        $u = [Uri]$Url
        if (-not $u.IsAbsoluteUri -or $u.Scheme -ne 'https') {
            Fail "refusing non-HTTPS URL: $Url"
        }
    }

    function Enable-Tls12 {
        try {
            [Net.ServicePointManager]::SecurityProtocol =
                [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
        } catch {}
    }

    function Get-ResponseFinalUri($Resp) {
        if (-not $Resp) { return '' }
        $baseProp = $Resp.PSObject.Properties['BaseResponse']
        if (-not $baseProp -or -not $baseProp.Value) { return '' }
        $base = $baseProp.Value
        $respUriProp = $base.PSObject.Properties['ResponseUri']
        if ($respUriProp -and $respUriProp.Value) {
            return [string]$respUriProp.Value.AbsoluteUri
        }
        $reqMsgProp = $base.PSObject.Properties['RequestMessage']
        if ($reqMsgProp -and $reqMsgProp.Value) {
            $reqUriProp = $reqMsgProp.Value.PSObject.Properties['RequestUri']
            if ($reqUriProp -and $reqUriProp.Value) {
                return [string]$reqUriProp.Value.AbsoluteUri
            }
        }
        return ''
    }

    function Resolve-LatestVersion([string]$Repo) {
        $latestUrl = "$Repo/releases/latest"
        Assert-HttpsUri $latestUrl
        Enable-Tls12
        try {
            $resp = Invoke-WebRequest -Uri $latestUrl -UseBasicParsing -MaximumRedirection 5 -ErrorAction Stop
            $finalUrl = Get-ResponseFinalUri $resp
            if ($finalUrl -match '^https://github\.com/smarzban/(?:file-viewer|herdr-file-viewer)/releases/tag/(v[0-9]+\.[0-9]+\.[0-9]+)$') {
                return $Matches[1]
            }
        } catch {
            Fail "could not resolve latest stable release from $latestUrl"
        }
        Fail 'unexpected latest-release redirect'
    }

    function Invoke-FvDownload([string]$Url, [string]$Dest) {
        Assert-HttpsUri $Url
        Enable-Tls12
        try {
            Invoke-WebRequest -Uri $Url -OutFile $Dest -UseBasicParsing -ErrorAction Stop | Out-Null
            return $true
        } catch {
            return $false
        }
    }

    $Version = $env:FILE_VIEWER_VERSION
    if (-not $Version) {
        $Version = Resolve-LatestVersion $RepoUrl
    }
    if ($Version -notmatch '^v[0-9]+\.[0-9]+\.[0-9]+$') {
        Fail 'FILE_VIEWER_VERSION must be a public release tag such as v1.19.0'
    }

    if ($env:FILE_VIEWER_INSTALL_DIR) {
        $InstallDir = $env:FILE_VIEWER_INSTALL_DIR
    } elseif ($env:LOCALAPPDATA) {
        $InstallDir = Join-Path $env:LOCALAPPDATA 'Programs\file-viewer\bin'
    } else {
        Fail 'LOCALAPPDATA or FILE_VIEWER_INSTALL_DIR is required'
    }
    if ($InstallDir -notmatch '^(?:[A-Za-z]:[\\/]|\\\\[^\\/]+[\\/][^\\/]+)') {
        Fail 'FILE_VIEWER_INSTALL_DIR must be an absolute path (for example C:\Users\you\bin)'
    }
    if ($InstallDir -match "[;\r\n]") {
        Fail 'installation directory cannot contain a semicolon or newline (PATH separators)'
    }
    if ($InstallDir.Length -gt 3) {
        $InstallDir = $InstallDir.TrimEnd('\', '/')
    }

    $Dest = Join-Path $InstallDir 'file-viewer.exe'
    if (Test-Path -LiteralPath $Dest) {
        $item = Get-Item -LiteralPath $Dest -Force
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            Fail "destination $Dest is a symlink; use its package manager or set FILE_VIEWER_INSTALL_DIR"
        }
        if ($item.PSIsContainer) {
            Fail "destination $Dest is a directory"
        }
    }

    $Base = "$RepoUrl/releases/download/$Version"
    $Asset = "file-viewer-$Triple.exe"
    $LegacyAsset = "herdr-file-viewer-$Triple.exe"

    $TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ('file-viewer-install-' + [System.Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null
    try {
        $TmpBin = Join-Path $TmpDir $Asset
        $TmpSums = Join-Path $TmpDir 'SHA256SUMS'

        Write-Output "Downloading file-viewer $Version for $Triple..."
        if (-not (Invoke-FvDownload "$Base/$Asset" $TmpBin)) {
            $TmpBin = Join-Path $TmpDir $LegacyAsset
            if (Invoke-FvDownload "$Base/$LegacyAsset" $TmpBin) {
                $Asset = $LegacyAsset
            } else {
                Fail "could not download $Asset for $Version"
            }
        }
        if (-not (Invoke-FvDownload "$Base/SHA256SUMS" $TmpSums)) {
            Fail "could not download SHA256SUMS for $Version"
        }

        $assetPattern = [regex]::Escape($Asset)
        $matchesList = @()
        foreach ($line in (Get-Content -LiteralPath $TmpSums)) {
            $cleanLine = $line.TrimEnd("`r")
            if ($cleanLine -match "^([0-9a-fA-F]{64}) [ *]${assetPattern}`$") {
                $matchesList += $Matches[1].ToLowerInvariant()
            }
        }
        if ($matchesList.Count -eq 0) { Fail "missing checksum for $Asset" }
        if ($matchesList.Count -gt 1) { Fail "duplicate checksum for $Asset" }
        $Expected = $matchesList[0]

        $Actual = Get-FvSha256Hex $TmpBin
        if (-not $Actual) { Fail 'no SHA-256 tool (Get-FileHash/certutil) available' }
        if ($Actual -ne $Expected) { Fail "checksum mismatch for $Asset; existing installation unchanged" }
        if ((Get-Item -LiteralPath $TmpBin).Length -le 0) { Fail "downloaded binary $Asset is empty" }
        Write-Output 'Verifying checksum... ok'

        if (-not (Test-Path -LiteralPath $InstallDir)) {
            New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
        }
        $Staged = Join-Path $InstallDir ('.file-viewer.' + [System.Guid]::NewGuid().ToString('N') + '.tmp')
        try {
            Copy-Item -LiteralPath $TmpBin -Destination $Staged -Force
            Move-Item -LiteralPath $Staged -Destination $Dest -Force
        } catch {
            if (Test-Path -LiteralPath $Staged) { Remove-Item -LiteralPath $Staged -Force -ErrorAction SilentlyContinue }
            throw
        }

        Write-Output ''
        Write-Output "Installed file-viewer $Version to $Dest"

        $pathEntries = @()
        if ($env:Path) {
            $pathEntries = ($env:Path -split ';') | ForEach-Object { $_.Trim().TrimEnd('\', '/') }
        }
        if ($pathEntries -notcontains $InstallDir.TrimEnd('\', '/')) {
            Write-Output ''
            Write-Output "Note: $InstallDir is not on your PATH. Add it to your user PATH to run file-viewer from any terminal."
        }

        Write-Output ''
        Write-Output 'Next steps:'
        Write-Output '  file-viewer              # open in the current terminal'
        if ($Asset -ne $LegacyAsset) {
            Write-Output '  file-viewer setup rex    # register Rex terminal actions and shortcuts'
        }
    } finally {
        if (Test-Path -LiteralPath $TmpDir) {
            Remove-Item -Recurse -Force -LiteralPath $TmpDir -ErrorAction SilentlyContinue
        }
    }
} -ShowHelp ([bool]$Help)
