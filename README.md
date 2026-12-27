# file-viewer

A git-aware, read-only terminal file viewer for Rex, herdr, and standalone terminals.

[![CI](https://github.com/smarzban/file-viewer/actions/workflows/ci.yml/badge.svg)](https://github.com/smarzban/file-viewer/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust 1.96+](https://img.shields.io/badge/rust-1.96%2B-orange.svg)
![Hosts: Rex • herdr • standalone](https://img.shields.io/badge/hosts-Rex%20%E2%80%A2%20herdr%20%E2%80%A2%20standalone-8a2be2)
![Platforms: linux • macOS • Windows (preview)](https://img.shields.io/badge/platforms-linux%20%E2%80%A2%20macOS%20%E2%80%A2%20Windows%20(preview)-informational)

> [!TIP]
> Get **[tsk](https://github.com/smarzban/tsk)** to keep your work and your agents' work on one board. TUI for you, CLI for them.

![file-viewer open in a split beside your work: the directory tree on the left, syntax-highlighted content on the right](assets/File-viewer.png)

## Highlights

- **Automatic view per file**: opens git-changed files as a diff (`delta`), Markdown rendered (`glow`), and source files syntax-highlighted (`bat`), falling back to plain text when a renderer is absent (`v` cycles views).
- **Git status in the tree**: `M`/`A`/`D`/`?` markers, changed-only filter (`c`), jump next/previous changed file (`]`/`[`), branch-vs-`HEAD` baseline toggle (`b`), and in-place worktree switching (`W`).
- **Search, pin, and annotate**: fuzzy file finder (`f`), project content search (`s`), in-file search (`/`) and go-to-line (`:`), side-by-side frozen pinned previews (`p`), session notes (`a`/`A`), and `path:line` copy (`L`).
- **Native Rex and herdr integration**: one-command Rex setup (`file-viewer setup rex`) and herdr plugin manifest (`herdr plugin install`) with split/window/floating-picker launchers, native `Z` zoom, and `W` active-agent badges, plus standalone terminal use.
- **Read-only by construction**: hands edits off to your `$EDITOR` (`e`) or OS apps (`O`/`R`), neutralizes terminal escape sequences, and hardens every `git` call for untrusted repositories. See [SECURITY.md](SECURITY.md).

## Contents

- [Quick start](#quick-start)
- [Usage](#usage)
- [Use with agents](#use-with-agents)
- [Configuration](#configuration)
- [Windows](#windows)
- [Documentation](#documentation)
- [Contributing](#contributing)
- [License](#license)

## Quick start

### Standalone (any terminal)

No Rust toolchain required — install via Homebrew (macOS & Linux):

```bash
brew install smarzban/tap/file-viewer
```

Or use the SHA-256-verified standalone installer (macOS arm64/x86_64, Linux x86_64):

```bash
curl -fsSL https://raw.githubusercontent.com/smarzban/file-viewer/main/scripts/install.sh | sh
```

On Windows PowerShell (x86_64 preview):

```powershell
irm https://raw.githubusercontent.com/smarzban/file-viewer/main/scripts/install.ps1 | iex
```

Or build from source on any platform with Rust 1.96+:

```bash
cargo install --git https://github.com/smarzban/file-viewer
```

Then run `file-viewer` in any directory. The TUI opens with the repository tree on the left and the selected file on the right (`git` on `PATH` enables status markers and diffs; press `q` or `Esc` to quit). See [docs/install.md](docs/install.md) for version pinning (`FILE_VIEWER_VERSION`) and custom install directories (`FILE_VIEWER_INSTALL_DIR`).

### Rex terminal

Requires Rex API revision 10 or newer (tested on Rex 1.0.1). Install `file-viewer` using Homebrew or one of the installers above, then register Rex actions and shortcuts:

```bash
file-viewer setup rex
```

`setup rex` validates your Rex version, checks `rex keymap --json` for conflicts, writes `~/.config/rex/file-viewer.lua`, adds `require("file-viewer")` to `~/.config/rex/init.lua`, runs `rex config check` (rolling back on error), and reloads Rex. Press `alt+f` for a split, `alt+shift+f` for a root-aware window, or `alt+d` / `alt+shift+d` for the floating directory picker. See [docs/rex.md](docs/rex.md) for custom keys, `--check`, and `--uninstall`.

### herdr

Requires herdr 0.7.5 or newer:

```bash
herdr plugin install smarzban/file-viewer
```

This downloads a SHA-256-verified prebuilt binary for released versions or falls back to `cargo build --release`. Bind a key in `~/.config/herdr/config.toml` (the herdr plugin id remains `herdr-file-viewer` so existing installs update without changing bindings):

```toml
[[keys.command]]
key = "prefix+f"
type = "plugin_action"
command = "herdr-file-viewer.open-file-viewer"
description = "open file viewer in split"
```

Run `herdr server reload-config` and press `prefix+f`. See [docs/summoning.md](docs/summoning.md) for the tab (`open-file-viewer-tab`) and directory-picker (`open-file-viewer-at`, `open-file-viewer-at-tab`) bindings.

### Optional renderers

Install `glow`, `delta`, and `bat` so Markdown, diffs, and code are styled instead of plain text:

```bash
brew install glow git-delta bat
```

On Linux or other package managers, run `scripts/install-renderers.sh` or see [docs/renderers.md](docs/renderers.md).

## Usage

Open a specific file or line directly:

```bash
file-viewer --open src/app.rs:42
```

Inside the viewer, keys do not use a host prefix (press bare `s` to search project contents, not `prefix+s`):

| Key | Action |
| --- | --- |
| `f` | Fuzzy-find any file in the tree |
| `s` | Search project contents; open a match at its line with `Enter` |
| `p` | Pin the current file side-by-side and keep browsing (compare across worktrees with `W`) |
| `a` / `A` | Annotate a file or line range; copy all notes out for an agent |
| `v` | Cycle the view (diff, rendered Markdown, syntax-highlighted source) |
| `]` / `[` | Jump to the next / previous changed file |
| `b` | Toggle the diff baseline between merge-base and `HEAD` |
| `W` | Switch to another git worktree in place |
| `L` | Enter line-select mode and copy a `path:line` or `path:start-end` reference |
| `Z` | Full-screen the current pane/block |
| `e` / `O` / `R` | Hand off to `$EDITOR`, OS default app, or file manager |
| `?` | Open help overlay: What's New, Keybindings, Settings, About |

![file-viewer rendering a markdown file with styled headings and inline code beside the git-status tree](assets/Markdown-view.png)

![file-viewer with a pinned preview beside the active file and directory tree](assets/Pinned-preview.png)

See [docs/keys.md](docs/keys.md) for every binding and mouse gesture, and [docs/usage.md](docs/usage.md) for the feature guide.

## Use with agents

- **CLI flags and environment variables**:
  - `file-viewer --open <path>[:line[-end]]` (or `FILE_VIEWER_OPEN=<target>`, legacy `HERDR_FILE_VIEWER_OPEN`) opens the TUI directly on that file or line and blocks until the user closes it.
  - `FILE_VIEWER_ROOT=<abs-dir>` (legacy `HERDR_FILE_VIEWER_ROOT`) sets the viewed root explicitly.
  - Non-interactive helper subcommands exit immediately without waiting for input: `file-viewer --print-root <dir>` prints the resolved root (canonicalized when it exists; exit 0, or exit 2 if the `<dir>` argument is omitted or empty), `file-viewer --open-direction` prints `right` or `down` (exit 0), and `file-viewer setup rex --check` prints `bound` or `unbound` (exit 0).
- **Opening a target pane from an agent**:
  - In **Rex**: `rex split --shell=none --split right --cwd "$HOME" --label Files --env "FILE_VIEWER_ROOT=$repo" --env "FILE_VIEWER_OPEN=src/app.rs:42" -- file-viewer`
  - In **herdr**: `herdr plugin pane open --plugin herdr-file-viewer --entrypoint file-viewer --placement split --direction right --focus --env "FILE_VIEWER_OPEN=src/app.rs:42"` (pass `--env "FILE_VIEWER_ROOT=$repo"` when needed; never pass `--cwd`).
- **Agent instructions**: install or read [`skills/file-viewer/SKILL.md`](skills/file-viewer/SKILL.md). Contributor instructions live in [`AGENTS.md`](AGENTS.md); the full docs index is [`docs/README.md`](docs/README.md).

## Configuration

An optional, read-only TOML file lets you override the editor, renderers, openers, startup toggles, tree layout, and `[keys]` remappings. Copy [`config.example.toml`](config.example.toml) as `config.toml` into:

- **Rex / standalone**: `~/.config/file-viewer/config.toml` (or `$XDG_CONFIG_HOME/file-viewer/config.toml`; existing `~/.config/herdr-file-viewer/config.toml` files are still read automatically as a fallback).
- **herdr**: the directory printed by `herdr plugin config-dir herdr-file-viewer`.

See [docs/configuration.md](docs/configuration.md) for every key and `[keys]` remapping, or open `?` -> **Settings** inside the viewer.

## Windows

Native Windows (`x86_64-pc-windows-msvc`) is supported as a preview; WSL runs the Linux binary without extra setup. See [docs/windows.md](docs/windows.md).

## Documentation

Full docs live in [docs/README.md](docs/README.md):

- [Using with Rex terminal](docs/rex.md): `file-viewer setup rex`, actions, default shortcuts, `Z` zoom, `W` agent badges, and floating picker.
- [Install & updating](docs/install.md): prebuilt vs. source builds, version pinning, local-dev linking, and update notices.
- [Summoning the viewer](docs/summoning.md): herdr open actions, idempotent launchers, split vs. tab, open-at-directory popup, and `--remote`.
- [Usage guide](docs/usage.md): tree navigation, git views, search, pinned previews, annotations, worktrees, and agent integration.
- [Keys & mouse](docs/keys.md): complete key table, mouse gestures, and editor hand-off.
- [Configuration](docs/configuration.md): full `config.toml` reference and `[keys]` remapping.
- [External renderers](docs/renderers.md): `glow`, `delta`, `bat`, bundled Markdown palette, and plain-text fallback.
- [Windows (preview)](docs/windows.md): native Windows specifics and WSL.
- [Architecture](ARCHITECTURE.md): single-process TUI layout, module map, and trust boundaries.
- [Security](SECURITY.md): threat model for untrusted repositories and vulnerability reporting.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) and [AGENTS.md](AGENTS.md) for build, test, and PR guidelines, or [open an issue](https://github.com/smarzban/file-viewer/issues).

## License

[MIT](LICENSE) © Saeed Marzban
