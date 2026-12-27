# Install & updating

Requirements: **Linux** or **macOS** (native Windows `x86_64-pc-windows-msvc` is a
[preview](windows.md)), with **Rex terminal** (API revision 10+), **herdr 0.7.5+**, or any
standalone terminal. **Git** must be on `PATH` at
runtime. The viewer shells out to the system `git` CLI (read-only subcommands) for the
git-aware tree (status markers, changed-only filter, baseline toggle) and the diff view.
Without git the viewer still opens, but those features are degraded (no status colors, no
diffs). git 2.39 (Apple's Xcode git) is supported. The optional renderers (`glow` / `delta` /
`bat`) are separate.
The system `curl` is optional: without it, document retrieval is unavailable without an error.
See [external renderers](renderers.md).

> **No Rust toolchain needed when a prebuilt exists.** `herdr plugin install smarzban/file-viewer`
> downloads a prebuilt, SHA-256-verified binary for your platform (macOS arm64/x86_64, Linux x86_64,
> Windows x86_64 preview).
> The prebuilt is matched by the **version the source declares**. When that version has a release,
> you get it even if `main` has newer commits since the tag (a note tells you when unreleased
> changes aren't in it). It builds from source with `cargo` (Rust 1.96+) only when there's no matching
> prebuilt: an unsupported platform, or a declared version that hasn't been released yet. The install
> command is the same either way.

**Install standalone / for [Rex terminal](rex.md) (no Rust required).** On macOS and Linux,
install via Homebrew:

```bash
brew install smarzban/tap/file-viewer
```

Or use the standalone installer scripts, which download a SHA-256-verified prebuilt binary over
HTTPS/TLS 1.2 without requiring Homebrew or `sudo`:

```bash
# macOS (arm64 / x86_64) and Linux (x86_64) — installs to ~/.local/bin/file-viewer:
curl -fsSL https://raw.githubusercontent.com/smarzban/file-viewer/main/scripts/install.sh | sh

# then, if you use Rex terminal, register actions & shortcuts (requires v2.0.0+):
file-viewer setup rex

# optional: pin a specific release tag or choose an absolute install directory:
FILE_VIEWER_VERSION=v2.0.0 FILE_VIEWER_INSTALL_DIR=/usr/local/bin \
  sh -c "$(curl -fsSL https://raw.githubusercontent.com/smarzban/file-viewer/main/scripts/install.sh)"
```

On Windows PowerShell (x86_64 preview — installs to `%LOCALAPPDATA%\Programs\file-viewer\bin\file-viewer.exe`):

```powershell
irm https://raw.githubusercontent.com/smarzban/file-viewer/main/scripts/install.ps1 | iex
```

Both installers honor `FILE_VIEWER_VERSION=vX.Y.Z` and `FILE_VIEWER_INSTALL_DIR=<abs-path>`, refuse
symlink or directory destinations, and leave any existing installation untouched on a checksum
mismatch.

On platforms without a prebuilt binary (for example Linux ARM64), build from source with Rust 1.96+:

```bash
cargo install --git https://github.com/smarzban/file-viewer
```

**Install through herdr.** At install time, herdr runs the manifest's `[[build]]` step. The step
downloads a prebuilt binary or compiles from source and produces
`./target/release/file-viewer`, which the viewer pane launches (the manifest keeps plugin id
`herdr-file-viewer` so existing herdr installs update in place with zero migration):

```bash
# install (and update, re-run any time to get the latest):
herdr plugin install smarzban/file-viewer
# …optional: pin a specific older version for reproducibility:
herdr plugin install smarzban/file-viewer --ref v1.18.0

# or, for local development, link this checkout in place:
cargo build --release            # plugin link does NOT run the [[build]] step, so build first
herdr plugin link /path/to/file-viewer
```

> You don't need `--ref` to stay current. A bare install pulls the latest. See [Updating](#updating).

Confirm it registered with `herdr plugin list`.

## After installing

herdr's install output is intentionally terse (`Installed …` / `Config: …`) and won't prompt you,
so two quick steps remain:

1. **Bind a key** to summon the viewer. See [Quick start](../README.md#quick-start) (or
   [Summoning the viewer](summoning.md) for split-vs-tab and the `--remote` caveat). No key bound
   yet? Open it once from the CLI:
   `herdr plugin action invoke open-file-viewer --plugin herdr-file-viewer`.
2. **(Optional) install the renderers** (`glow` / `delta` / `bat`) so markdown, diffs, and code are
   styled instead of plain text. See [external renderers](renderers.md). The viewer works without
   them (plain-text fallback).

## Updating

Updates are manual. An advisory status row can point to `?` for release details; re-run your
installer to get the latest:

```bash
# Homebrew:
brew upgrade smarzban/tap/file-viewer

# standalone installer:
curl -fsSL https://raw.githubusercontent.com/smarzban/file-viewer/main/scripts/install.sh | sh

# herdr:
herdr plugin install smarzban/file-viewer
```

- You **don't** need `--ref` to stay current; it only *pins* a specific version (and a pin stays
  pinned until you change it).
- Want a heads-up the moment a release ships? On GitHub, select **Watch**, then **Custom**, then
  **Releases**.
- Prefer no remote notices? Set [`update_check = false`](configuration.md), or set
  `FILE_VIEWER_NO_UPDATE_CHECK` (legacy `HERDR_FILE_VIEWER_NO_UPDATE_CHECK` also works) when the
  config key is absent. The check otherwise runs at most once per 24h and never blocks the viewer
  when offline.
