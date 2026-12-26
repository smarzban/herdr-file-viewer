# Using with Rex terminal

**herdr-file-viewer** supports [Rex terminal](https://www.superlogical.com/rex/docs) natively
alongside herdr. Every core viewer feature works identically — `glow`/`delta`/`bat` rendering
(including the bundled WCAG AA markdown palette even from a standalone binary), `f`, `s`, `/`,
`:`, `L`, `a`/`A`, `p`, `c`/`d`/`b`/`D`/`v`/`w`/`i`/`x`, `y`/`Y` (OSC 52 clipboard), `e`
(`$EDITOR`), `O`/`R`, `?`, and focus-in git refresh — plus native Rex host integration:

- **`Z` full-screen zoom** zooms and restores the Rex block (`rex zoom --on` / `--off`).
- **`W` worktree switcher** queries the current Rex session's terminal blocks (`program_status`
  + `process`) to show live agent badges and pre-select an active-agent worktree.
- **`open at…` (`--pick-root`)** runs in a centred floating Rex layer and opens the chosen
  directory (or file) in a new Rex split (honouring `open_direction`) or window.
- **Root-aware window deduplication** focuses an existing `Files` window for the same repository
  instead of opening a duplicate.

Requires **Rex API revision 10 or newer** (tested on Rex 1.0.1 / API revision 31).

## Quick setup

Build or install the `herdr-file-viewer` binary, then run:

```bash
herdr-file-viewer setup rex
```

`setup rex`:
1. Verifies the Rex CLI version (`rex --autostart=false version`).
2. Checks `rex keymap --json` so it never silently overwrites an existing shortcut.
3. Writes a managed module `herdr-file-viewer.lua` beside Rex's `init.lua` and adds one
   `require("herdr-file-viewer")` line to `init.lua` (backing up `init.lua` first).
4. Runs `rex config check` (restoring both files byte-for-byte if Rex reports an error) and
   reloads Rex (`rex config reload`).

## Actions & default shortcuts

| Action | Default shortcut | Behaviour |
| --- | --- | --- |
| `file_viewer_split` | `alt+f` | Open the viewer in a split beside the focused pane (`open_direction` sets right vs. below). |
| `file_viewer_tab` | `alt+shift+f` | Open the viewer in its own Rex window, or focus an existing `Files` window for this repo. |
| `file_viewer_at` | `alt+d` | Ask for a directory (or file) in a floating layer, then open a split there. |
| `file_viewer_at_tab` | `alt+shift+d` | Ask for a directory (or file) in a floating layer, then open a new window there. |

All four actions also appear in Rex's command palette under **File Viewer**.

## Customising or removing

```bash
# Override any default shortcut (or pass `none` to keep an action palette-only):
herdr-file-viewer setup rex --split-key alt+v --at-tab-key none

# Re-running without key flags keeps your previously chosen shortcuts:
herdr-file-viewer setup rex

# Probe whether Rex integration is installed (prints `bound` or `unbound`, never calls `rex`):
herdr-file-viewer setup rex --check

# Skip reloading Rex after writing:
herdr-file-viewer setup rex --no-reload

# Remove `herdr-file-viewer.lua` and its `require` line cleanly:
herdr-file-viewer setup rex --uninstall
```

## Configuration & environment

- **Viewer config:** outside herdr, the viewer reads `~/.config/herdr-file-viewer/config.toml`
  (or `$XDG_CONFIG_HOME/herdr-file-viewer/config.toml`; `%USERPROFILE%\.config\herdr-file-viewer\config.toml`
  on Windows). See [Configuration](configuration.md).
- **Rex CLI discovery:** uses `$REX_BIN` if set, then `rex` on `PATH`, then on macOS
  `/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex`.
- **Rex config path:** uses `$REX_CONFIG` if set, else `$XDG_CONFIG_HOME/rex/init.lua` /
  `~/.config/rex/init.lua` (or `%APPDATA%\rex\init.lua` on Windows).
- **Host isolation:** the viewer only talks to `herdr` when launched inside herdr (`HERDR_ENV=1`,
  `HERDR_PANE_ID`, `HERDR_PLUGIN_CONTEXT_JSON`, `HERDR_BIN_PATH`, or `HERDR_PLUGIN_CONFIG_DIR`)
  and only talks to `rex` when launched inside Rex (`REX_SESSION` or `REX_BLOCK`), so running both
  on the same machine never cross-talks.
