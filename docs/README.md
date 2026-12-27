# Documentation

These are the full docs for **file-viewer**, a git-aware, read-only terminal file viewer for Rex,
herdr, and standalone terminals. Start with the [README](../README.md) for an overview and quick
start.

## Where to start

- **Using Rex terminal?** Read [Using with Rex terminal](rex.md) (`file-viewer setup rex`).
- **Using herdr?** Read [Summoning the viewer](summoning.md) to bind a key and open it, then read
  the [Usage guide](usage.md).
- **Want to know a key?** See [Keys and mouse](keys.md).
- **Customizing it?** See [Configuration](configuration.md).
- **On Windows?** See [Windows (preview)](windows.md).
- **Contributing?** See [CONTRIBUTING](../CONTRIBUTING.md).

## Pages

| Page | What's in it |
| --- | --- |
| [Install & updating](install.md) | Prebuilt vs. source, pinning a version, local development linking, and remote notices (the advisory status row and What's New). |
| [Summoning the viewer](summoning.md) | The open actions, the idempotent launcher, split vs. tab, opening at another directory, and the `--remote` caveat. |
| [Usage guide](usage.md) | A feature-by-feature tour of the tree, open-at-launch, view modes, git awareness, find/search, copying, hand-offs, worktrees, and help. |
| [Keys & mouse](keys.md) | The complete key table, mouse gestures, and the editor hand-off (`$EDITOR` troubleshooting). |
| [Configuration](configuration.md) | The full `config.toml` reference for editor, renderer, and opener commands, startup toggles, tree layout, and `[keys]` remapping. |
| [External renderers](renderers.md) | The optional `glow` / `delta` / `bat` integrations and the plain-text fallback when they're absent. |
| [Rex terminal](rex.md) | Native Rex terminal setup (`setup rex`), actions, default shortcuts, `Z` zoom, `W` agent badges, and floating `--pick-root`. |
| [Windows (preview)](windows.md) | Native-Windows specifics: the `-windows` action ids, preview-channel requirement, and WSL. |

## Beyond the essentials

- [Architecture](../ARCHITECTURE.md) explains the single-process TUI, component map, off-thread
  rendering, and core decisions.
- [Security](../SECURITY.md) describes the threat model, controls for untrusted content, and
  vulnerability reporting.
- [Changelog](../CHANGELOG.md) contains the release history, which is also available in the `?`
  overlay under What's New.
