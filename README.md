# herdr-file-viewer

[![CI](https://github.com/smarzban/herdr-file-viewer/actions/workflows/ci.yml/badge.svg)](https://github.com/smarzban/herdr-file-viewer/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust 1.96+](https://img.shields.io/badge/rust-1.96%2B-orange.svg)
![herdr 0.7.5+](https://img.shields.io/badge/herdr-0.7.5%2B-8a2be2)
![platforms: linux • macOS • Windows (preview)](https://img.shields.io/badge/platforms-linux%20%E2%80%A2%20macOS%20%E2%80%A2%20Windows%20(preview)-informational)

**A git-aware, read-only file viewer in a herdr pane.** Tree on the left. On the right, the view
that file deserves: a **diff** if it changed, **rendered markdown**, or **highlighted code**.
Agents can drop you on a file or a line. You pin one file, mark a range, and paste those notes
back into the chat. It never touches your files.

> [!TIP]
> Get **[tsk](https://github.com/smarzban/tsk)** to keep your work and your agents' work on one board. TUI for you, CLI for them.

![herdr-file-viewer open in a herdr split beside your work: the directory tree on the left, syntax-highlighted content on the right](assets/File-viewer.png)

*The right view per file, here a markdown file rendered (headings, inline code, tables) in your terminal's theme:*

![herdr-file-viewer rendering a markdown file: colored headings and styled inline code on the right, the git-status tree on the left](assets/Markdown-view.png)

*The same tree and content can fill the terminal:*

![herdr-file-viewer running full-screen](assets/File-Viewer-FS.png)

*Pin a file with `p` and keep browsing: tree, the file you are on, and a frozen `Pinned: [main]` beside it:*

![herdr-file-viewer with a pinned preview: tree on the left, the active file in the middle, a frozen pin of another file on the right](assets/Pinned-preview.png)

## Why you'd want it

- **The right view, automatically.** A changed file opens as a diff. A README renders. Code is
  highlighted. No `cat`, no mode switch, no commands. Press `v` only when you want something else.
- **Find the path or the text.** `f` fuzzy-finds a file name; `s` searches project contents and
  shows each matching `path:line` with an excerpt. Press `Enter` to open the source at that line.
- **Git in the tree.** `M`/`A`/`D`/`?` on every row, a changed-only filter (`c`), jump next/prev
  changed file (`]`/`[`), flip the baseline between your branch and `HEAD` (`b`). Not a separate
  git client.
- **Pin one file, keep browsing.** `p` freezes it on the right. Switch worktree (`W`) and compare
  it with another checkout, or pin the old version and walk the new one.
- **Agents show you the spot. You send notes back.** Teach them the [bundled skill](skills/herdr-file-viewer/SKILL.md)
  and "open `src/app.rs:42` in Files" lands you there. Mark a file or a range (`a`), copy the
  notes (`A` then `y`), paste them into the chat.
- **Edit in *your* editor.** `e` suspends the viewer and opens the file in neovim, vim, micro, or
  whatever you set as `editor` (else `$EDITOR`). You change the file there; the viewer never writes
  it, and comes back when you quit the editor.
- **Beside your work, safe on anything.** One keypress in a herdr split (or its own tab). Read-only,
  hardened for an agent's worktree or a fresh clone. Delegates rendering to `glow` / `delta` / `bat`.
  See [SECURITY.md](SECURITY.md).

## Highlights

The [full key and mouse reference](docs/keys.md) lists every binding. The [usage
guide](docs/usage.md) explains each feature. These are the main keys:

| Key | Does |
| --- | --- |
| `f` | Fuzzy-find any file in the tree |
| `s` | Search project contents; open a matching `path:line` with `Enter` |
| `p` | Pin the current file and keep browsing (compare across worktrees with `W`) |
| `a` / `A` | Annotate a file or range; copy the notes out for an agent |
| `v` | Cycle the view (diff ⇄ rendered ⇄ syntax) |
| `]` / `[` | Jump to the next / previous changed file |
| `b` | Flip the diff baseline: your branch's merge-base ⇄ `HEAD` |
| `W` | Switch to another git worktree, in place |
| `L` | Copy a `path:line` reference (or the selected lines) |
| `Z` | Full-screen the current file |
| `e` / `O` / `R` | Hand off: editor / OS default app / file manager |
| `?` | Help overlay: What's New, keys, settings, about |

## Quick start

```bash
# 1. Install the plugin (downloads a prebuilt binary for released versions; otherwise builds from source):
herdr plugin install smarzban/herdr-file-viewer

# 2. (recommended) install the renderers, so markdown / diffs / code are styled, not plain text:
brew install glow git-delta bat     # macOS, or use your package manager
#   Linux / cross-platform: run scripts/install-renderers.sh from the plugin dir (`herdr plugin list`)
```

Then **bind a key** in your herdr config (`~/.config/herdr/config.toml`) so one press summons it:

```toml
[[keys.command]]
key = "prefix+f"
type = "plugin_action"
command = "herdr-file-viewer.open-file-viewer"
description = "open file viewer in split"

[[keys.command]]
key = "prefix+shift+f"
type = "plugin_action"
command = "herdr-file-viewer.open-file-viewer-tab"
description = "open file viewer in tab"

[[keys.command]]
key = "prefix+d"
type = "plugin_action"
command = "herdr-file-viewer.open-file-viewer-at"
description = "open file viewer at… (split)"   # asks for a directory in a popup

[[keys.command]]
key = "prefix+alt+d"
type = "plugin_action"
command = "herdr-file-viewer.open-file-viewer-at-tab"
description = "open file viewer at… (tab)"     # same popup, opens a new tab
```

Run `herdr server reload-config`, then press your key. The plugin includes the split-pane viewer and
its open actions, which register during installation. You only need to add the keybinding.

Once the viewer has focus, press bare `s` to search project contents — not `prefix+s`, which is
Herdr's default shortcut for its own Settings screen. Viewer keys do not use the Herdr prefix.

The docs cover [installing and updating](docs/install.md),
[summoning the viewer](docs/summoning.md) (split vs. tab, opening at another directory, the
launcher, `--remote`), [Rex terminal setup](docs/rex.md) (`herdr-file-viewer setup rex`),
[external renderers](docs/renderers.md), and the [keys reference](docs/keys.md).

## Configuration

An optional, **read-only** TOML config file lets you override the editor, renderer and opener
commands, startup toggles, tree layout, and keybindings. A fully commented
[`config.example.toml`](config.example.toml) ships in the plugin folder. Copy it as `config.toml`
into the directory printed by `herdr plugin config-dir herdr-file-viewer`, then uncomment the
settings you want.

The full reference covers the file location, precedence, every key, and `[keys]` remapping. Read it
in **[docs/configuration.md](docs/configuration.md)**. See your effective settings any time in the
`?` help overlay's **Settings** section.

## Windows

Native Windows is supported as a **preview** (install works the same way; the open actions use
`-windows` action ids and herdr's preview channel). WSL works today with zero extra setup. See
[docs/windows.md](docs/windows.md).

## Documentation

Full docs live in **[docs/](docs/README.md)**:

- **[Install & updating](docs/install.md)**: prebuilt vs. source, pinning a version, local-dev linking, and remote notices.
- **[Summoning the viewer](docs/summoning.md)**: the open actions, the idempotent launcher, split vs. tab, opening at another directory, and the `--remote` caveat.
- **[Usage guide](docs/usage.md)**: a feature-by-feature tour of the whole viewer.
- **[Keys & mouse](docs/keys.md)**: the complete key table, mouse gestures, and editor hand-off.
- **[Configuration](docs/configuration.md)**: the full `config.toml` reference and `[keys]` remapping.
- **[External renderers](docs/renderers.md)**: the optional `glow` / `delta` / `bat` integrations and the plain-text fallback.
- **[Windows (preview)](docs/windows.md)**: native-Windows specifics and WSL.
- **[Architecture](ARCHITECTURE.md)**: one in-process TUI owning both columns, the component map, and the core decisions.
- **[Security](SECURITY.md)**: the threat model for opening untrusted content, and how to report a vulnerability.

## Contributing

Bug reports and feature requests are welcome. [Open an
issue](https://github.com/smarzban/herdr-file-viewer/issues), or see
[CONTRIBUTING.md](CONTRIBUTING.md) to build, test, and submit a change.

## License

[MIT](LICENSE) © Saeed Marzban
