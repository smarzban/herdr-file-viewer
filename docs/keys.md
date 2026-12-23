# Keys & mouse

This page lists every viewer key and mouse gesture. See the [usage guide](usage.md) for feature
explanations and [configuration keybindings](configuration.md#keybindings) to remap global keys.

The viewer is **keyboard-first**: every function has a key and nothing requires a mouse. The mouse
is additive and on by default.

## Keys

| Key | Action |
| --- | --- |
| `↑` / `k`, `↓` / `j` | Move the tree cursor, or **scroll the content pane** vertically when it is focused |
| `Space` / `PageDown`, `PageUp` | Move **one screenful** — page the content pane when it is focused, otherwise jump the tree cursor a page. The step is the focused pane's live height, so it follows a resize and stays a screenful in the narrow single-column layout. `Space` for page-down matches the pager convention (`less`, `more`, `man`, and so `bat`); `less`'s page-up `b` is unavailable here because it is `toggle_baseline`, so remap `page_up` if you want it |
| `→` / `l` | Expand the selected directory, or **scroll the content pane right** when it is focused |
| `←` / `h` | Collapse the selected directory. In the normal tree, on a **file** or an already-collapsed directory, walks up to and collapses the nearest visible parent, so repeated presses climb the tree. In changed-only (`c`) and status (`d`) views it keeps the existing collapse behavior, or **scroll the content pane left** when it is focused |
| `x` | **Close all**: close every open folder in the tree, at every depth, and move the cursor to the top-level folder that held the selection. Inert unless the **tree** is focused, so it never replaces a file you are reading (content pane, zoom or pinned preview), and inert in changed-only (`c`) and status (`d`) views, whose folders are always open |
| `H` (Shift+`h`) | Scroll the **tree** pane left (long / deeply-nested rows), inert unless the tree is focused |
| `L` (Shift+`l`) | Focus-gated: with the **tree** focused, scroll it right (long / deeply-nested rows); with the **content pane** focused (or zoomed), enter **line-select mode** to select lines and copy either a `file:line` reference or the content itself (see [below](#copy-a-line-reference-or-line-content-l)) |
| _line-select mode_ | `j`/`k` (or `↑`/`↓`) move the marker, `Shift`+move (`J`/`K`, Shift+`↑`/`↓`) extends a line selection; **click-drag** with the mouse selects **text** (character-granular); `a` adds an annotation for the selected line/range, `Enter` copies the `path:line` / `path:start-end` **reference**, `y`/`Y` copies the selected **content**, `Esc` exits |
| `Enter` | Activate the selection: expand/collapse a directory, or open a file in **zoom mode** (content full-screen) |
| `i` | Toggle gitignored files |
| `.` | Toggle hidden (dot-prefixed) files and folders |
| `c` | Toggle changed-files-only (baseline-aware: follows `b`) |
| `d` | **Git-status mode** (toggle): restrict the tree to current working-tree status (`M`/`A`/`?`/`D`) and force working-tree diffs in the content pane (file or directory-scoped). Mutually exclusive with `c`; press `d` again to leave |
| `b` | Toggle the diff baseline (base branch ⇄ `HEAD`) for `c` and normal diffs; while `d` is on, content stays working-tree |
| `D` (Shift+`d`) | In Diff/FullDiff views, cycle diff presentation through `delta` unified, side-by-side, and plain, unstyled `git diff` text |
| `v` | Cycle the content view mode |
| `e` | Open the selected file in `$EDITOR` (see [Opening in an editor](#opening-in-an-editor)) |
| `O` (Shift+`o`) | **Open with default app**: hand the selected file or directory to the OS default application (e.g. an image opens in the system viewer). Read-only hand-off; non-blocking (the viewer keeps running) |
| `R` (Shift+`r`) | **Reveal in file manager**: open the OS file manager (Finder / Explorer / a Linux file manager) with the selected entry highlighted where supported, so you can drag it out (e.g. into Slack). Read-only hand-off |
| `f` | **Go to file**: open a fuzzy finder over every file in the tree; type to filter, `↑` / `↓` move, `Enter` opens the selected file and focuses its active preview, `Esc` cancels (`←` / `→` scroll long paths) |
| `s` | **Search project contents**: literal smartcase search across the `i` scope in effect when the popup opens; results show `path:line` plus an excerpt. `↑` / `↓` move, `Enter` opens source view at that line, `Esc` cancels, and `←` / `→` scroll long rows. Dotfiles are included independently of `.`, while `.git/` is always excluded |
| `:` | **Go to line**: open a prompt and jump the content pane to a source line by number (`Enter` jumps, `Esc` cancels; out-of-range clamps to the last line). Works in any view; in a rendered-markdown or diff view, confirming switches to the line-numbered content view and jumps there |
| `/` | **Search in file**: open a prompt and highlight every match in the content pane as you type; `Enter` commits the search (highlights persist), `Esc` clears it and restores the scroll. Smartcase (a lowercase query is case-insensitive; a capital makes it case-sensitive). Works in any view |
| `n` / `N` (Shift+`n`) | After a committed search, jump to the **next** / **previous** match and scroll it into view, wrapping at the ends with a notice |
| `]` / `[` | Jump the tree cursor to the **next** / **previous** changed file, wrapping at the ends with a notice — step through a review one file at a time instead of arrowing past directory rows. Walks the same set the tree filters by (working-tree status while `d` is on, else the baseline-aware set behind `c` / `b`), in the order the tree lists them top-to-bottom, and expands a collapsed directory to reach a changed file inside it. It stays inside the tree you have filtered to: a changed file your current filters hide (`.`, `i`) is skipped rather than revealed, so `]` never turns a filter off behind your back. Inert outside a git repo; with nothing changed it says so |
| `y` | Copy the selected file's **repo-relative** path to the clipboard (e.g. `src/app.rs`) |
| `Y` | Copy the selected file's **absolute** path to the clipboard |
| `a` | **Add annotation**: open the annotation editor for the selected file (`←`/`→` or `Home`/`End` move the text cursor, `Enter` saves, `Esc` cancels). Annotations live only for this viewer session and never modify the file |
| `A` (Shift+`a`) | **Show annotations**: open the session overview; fixed keys `j`/`k` or `↑`/`↓` move, `Enter`/`e` edits, `d` deletes one, `D` (Shift+`d`) clears all immediately, `y` copies all, and `Esc`/`q` closes |
| `Tab` | Move focus between visible regions. With a pin: tree → active preview → pinned preview → tree; when the pin is hidden for space, tree → active preview |
| `<` / `>` | Narrow / widen the outer tree column (move the tree/content divider) |
| `w` | Toggle line wrapping for the content pane. For rendered markdown this switches between the fit-to-pane view (wide tables sized to fit, over-long cells shown as `…`) and a wide view that renders tables at full width and scrolls horizontally (`←`/`→`) so you can read every cell |
| `z` | Zoom: hide the tree so the content pane fills the frame; press again (or `q`/`Esc`) to restore the two-column layout |
| `p` | Pin the settled file preview as a frozen in-memory reference alongside the active preview; press again on that same file to remove it, or on another file to replace it. `Tab` then cycles tree → active preview → pinned preview → tree; if there is not room, the pin persists and the active preview explains how to widen it |
| `{` / `}` | With a preview pinned, shrink / grow its horizontal share in 5-point steps (20–80%) by moving the **preview divider**; the outer tree/content divider stays put. Inert with no pin |
| `Z` (Shift+`z`) | **Full-screen a file** (toggle): open the selected file like `Enter` _and_ zoom the viewer's herdr pane to fill the whole terminal, so the file takes over the entire screen instead of just the split. Press `Z` again (or `Esc`/`q`, or `z`) to return to the normal two-column split; switching worktree or quitting also restores the pane. On a directory it just expands/collapses like `Enter`; falls back to the in-pane zoom when the host isn't herdr |
| `r` | Refresh the tree and git state: pick up changes made outside the viewer (a file created or deleted, a merge / pull / commit elsewhere) |
| `W` (Shift+`w`) | **Switch worktree**: open a picker of the repo's git worktrees and re-root the viewer to the one you pick (read-only; no branch checkout). Marks the current worktree and pre-selects the one with an active herdr agent; `↑`/`↓` move, `←`/`→` scroll long paths, `Enter` switches, `Esc` cancels. A switch clears annotations (their targets belong to the old root), so with any held it confirms first (`y` copies them and switches, `Enter` switches and discards, `Esc` cancels) |
| `?` (Shift+`/`) | Open help with **What's New** details selected first, including updates and spotlights; `Esc` / `q` closes it |
| _help overlay_ | `Tab` / `→` next section, `Shift`+`Tab` / `←` previous, `1`-`9` jump to a section, `j`/`k` and `↓`/`↑` scroll, the mouse wheel scrolls, clicking a tab selects it, and `?` closes like `Esc` / `q` |
| `u` | Dismiss the advisory status row for this session and remember the current Spotlight across launches; **What's New** stays available |
| `q` / `Esc` | Back out of zoom if zoomed; otherwise close the viewer and return to the prior pane. With annotations held, a confirm appears first (`y` copies them and quits, `q` quits and discards, `Esc` returns to the viewer): they are session-only, so quitting destroys them. Skip it with `confirm_discard = false` |

These are the **default global** keys. Remap them with a `[keys]` table in the
[config file](configuration.md#keybindings). The `f` and `s` keys that open their popups are
remappable; once either popup is open, its query, arrow, `Enter`, and `Esc` controls are fixed. Keys
handled inside line-select mode, the annotation editor/overview, and other modals are likewise fixed
and not remappable; remapping global `a` or `A` does not change a modal's local controls.

`Tab` to the content pane, then the arrow keys (or `h`/`j`/`k`/`l`) scroll it in all four
directions; `Tab` back to the tree to move between files. Long lines wrap in prose (markdown /
plain text); diffs and code keep their original lines so columns stay aligned. Scroll
sideways with `←`/`→`, or press `w` to wrap them instead. Rendered markdown fits the pane by
default (wide tables sized to fit, over-long cells shown as `…`); press `w` for a wide view that
renders tables at full width and scrolls sideways so you can read every cell. The layout reflows
automatically when the pane is resized.

**Git state stays current.** The viewer rereads git status when the pane **regains focus**, so a
merge, pull, or commit in another pane appears automatically. Press `r` for a full refresh. A focus
refresh updates tree status without changing the content scroll, and reloads the open file in
place when it was edited, its git status changed, or (for a diff) HEAD moved.

Character keys with a control modifier are normally inert, so terminal chords such as `Ctrl+C` do
not trigger a viewer action; `Shift` is permitted for keys such as `<`, `>`, `{`, and `}` (and `a`/`A`,
`y`/`Y`, `D`, `W`, `N`, `O`, `R`, `Z`, `?`, `H`/`L`, `J`/`K` in line-select mode, and `d`/`D` in the
annotation overview).

**On Windows only**, `Ctrl+Alt`+character (with optional `Shift`) is treated as typing (AltGr), not
as a chord. Crossterm 0.29's Windows input path reports AltGr as the generic `Ctrl+Alt` combination,
so a genuine Windows `Ctrl+Alt`+character chord is ambiguous with AltGr typing a bound character:
pressing AltGr+`?` on a Brazilian ABNT2 keyboard still opens (or closes) the help overlay, and the
same applies to whatever character any of your bindings use, including a custom `[keys]` remap.
(Some layouts produce other characters via AltGr too, e.g. `[`/`]` or `{`/`}` on German and Spanish ones;
`[`/`]` keep their changed-file movement and `{`/`}` their pinned-preview resizing.) `Ctrl` alone, `Alt`
alone, `Ctrl+Alt` on a non-character key (`Ctrl+Alt+↑`), and `Ctrl+Alt` plus any modifier other than
optional `Shift` stay inert. Linux and macOS decoding is unchanged. To prevent a particular Windows
`Ctrl+Alt` chord from triggering its viewer action, rebind that action off the character in
[`[keys]`](configuration.md#keybindings).

### Copy a path (`y` / `Y`)

`y` copies the selected file's repo-relative path; `Y` copies its absolute path, handy for pasting
into a prompt, a command, or an agent. The copy uses the terminal's **OSC 52** clipboard escape, so
it travels through herdr (and SSH) to your real clipboard with no extra tooling. A confirmation
appears in the notices strip. If nothing lands on your clipboard, your terminal likely needs OSC 52
/ clipboard-write enabled (e.g. in tmux, `set -g set-clipboard on`).

### Copy a line reference or line content (`L`)

With the content pane focused (or zoomed), `L` enters **line-select mode**: a marker lands on the
top visible line, `j`/`k` (or `↑`/`↓`) move it, and holding `Shift` (`J`/`K`, or Shift+`↑`/`↓`)
extends a whole-line selection. Or **click-drag with the mouse** to select **text**
character-by-character: press where the selection starts, drag to where it ends (the pane scrolls if
you drag past an edge), release; the selected characters are highlighted as you go. One selection,
two products:

- **`Enter` copies a repo-relative reference**: `src/app.rs:42` for a single line,
  `src/app.rs:42-58` for a range (a mouse selection references the lines it spans), ready to
  paste into an agent chat or an issue to point at exact lines.
- **`y` / `Y` copy the content itself**: for a line selection, the lines joined by newlines; for
  a mouse text selection, exactly the characters you dragged over. The syntax view's line-number
  gutter is stripped and indentation is preserved, so it pastes as real code.
- **`a` adds an annotation** whose target is the selected line/range (or all lines covered by a
  mouse text selection). This `a` is a fixed line-select control, independent of the remappable
  global `add_annotation` key.

A confirmation notice names what was copied. Both copies use the same **OSC 52** path as the
tree's `y`/`Y`. `Esc` leaves the mode.

The viewer leaves `Shift`+mouse to the terminal so native selection and copying still work.
Selection also works in views wrapped with `w`; the viewer maps each click through the displayed
wrapping. Because selection maps only to source text, entering line-select from rendered markdown or
a diff switches the file to the line-numbered content view. With the **tree** focused, `L` scrolls
the tree horizontally instead. The focused pane determines the action.

## Mouse

The viewer is keyboard-first; the mouse is additive and on by default:

| Gesture | Action |
| --- | --- |
| **Click** a tree row | Select it (focus the tree) |
| **Double-click** a folder | Expand / collapse it (same as `Enter`) |
| **Double-click** a file | Open it in **zoom mode**: content full-screen (same as `Enter`) by default; configurable via [`double_click_file`](configuration.md) to `"open_with_app"` (`O`) or `"open_in_editor"` (`e`) |
| **Double-click** the content title | Toggle zoom: hide or show the tree (same as `z`). The filename sits on the content pane's top border, so this works even when the tree is already hidden |
| **Wheel** over the content pane | Scroll it vertically; over the tree, move the selection |
| **Horizontal wheel / swipe** | Scroll the content, or the tree, sideways (terminal-dependent, see below) |
| **Drag** a scrollbar | Scroll that pane: drag ↕ on a vertical bar, ↔ on a horizontal bar; pressing the track jumps there |
| **Drag** the divider | Resize the tree / content split |
| **Drag** over the content text | **Select and copy text**: the selection highlights character-by-character as you drag (auto-scrolling past an edge) and is copied to the clipboard on release; no mode needed. Works in wrapped views (prose/markdown) too. `Esc`, a click elsewhere, or switching files clears the highlight |

**`Shift`+drag is left to your terminal**, so its native select-and-copy still works while the
viewer owns ordinary clicks: herdr reserves `Shift`+mouse for exactly this. (herdr forwards
mouse events to the pane because the viewer requests capture.)

**Horizontal mouse scroll is terminal-dependent**: it works only where your terminal emits
horizontal-scroll events (`ScrollLeft` / `ScrollRight`); many terminals send nothing for a
sideways trackpad swipe. The `←` / `→` keys always scroll the content sideways, and `H` / `L`
always scroll the tree sideways, regardless of terminal.

Configure the mouse-wheel step with [`scroll_lines`](configuration.md) and the tree file
double-click action with [`double_click_file`](configuration.md).

## Opening in an editor

`e` opens the selected file in an external editor; the viewer suspends, runs the editor, and resumes
when it exits. The viewer never edits a file itself. Choose the editor in one of two ways. The
config key is more reliable:

- **Recommended: set `editor` in [config.toml](configuration.md)** (e.g. `editor = "code --wait"`,
  or `"vim"`). It takes precedence over `$EDITOR` and avoids the server-environment problem below.
  It needs no shell-rc edit or server restart.
- **Fallback: `$EDITOR`.** With no `editor` configured, `e` uses the `$EDITOR` environment variable
  (e.g. `vim`, or `"code --wait"` for editors that fork). Zero config if it's already set.

On Linux and macOS, if `e` says "no editor configured," neither source is set (Windows falls back
to Notepad): add `editor` to your config (simplest),
or export `$EDITOR` where the herdr server can see it (expand below).

<details>
<summary><strong>Why <code>$EDITOR</code> sometimes isn't seen (and how to fix it)</strong></summary>

The viewer reads `$EDITOR` from the **herdr server's** environment (the server spawns every pane),
*not* from the shell you happen to be attached from. So if `$EDITOR` is set in your interactive
shell but the server was started without it (common with `mosh`, `systemd`, or any login manager
that doesn't source your shell startup files), the viewer won't see it. Setting `editor` in the
[config file](configuration.md) sidesteps all of this; to make `$EDITOR` itself work:

1. **Export `$EDITOR` in the startup file your server's launch actually reads.** Pick the line(s)
   that match how herdr starts on your machine:

   ```bash
   # zsh: interactive shells read ~/.zshrc; ~/.zshenv is read by *every* zsh invocation
   echo 'export EDITOR=vim' >> ~/.zshrc

   # bash: add to both, so interactive and login shells agree
   echo 'export EDITOR=vim' >> ~/.bashrc
   echo 'export EDITOR=vim' >> ~/.profile

   # mosh / `sh -lc` / any POSIX login-shell launch (e.g. herdr started over SSH+mosh)
   echo 'export EDITOR=vim' >> ~/.profile
   ```

   If you're unsure which applies, adding it to **`~/.profile`** covers the login-shell launch
   paths; keep it in your shell's rc too for interactive use.

2. **Restart the herdr server** so it re-reads the environment: `reload-config` and `prefix+q`
   are **not** enough (the first doesn't re-read env; the second only quits the client and leaves
   the detached server running with its old environment):

   ```bash
   herdr server stop   # stops the background daemon: ends all panes, so finish in-flight work first
   herdr               # relaunch from a shell where `echo $EDITOR` already prints your editor
   ```

3. **Verify:** open any shell pane *inside* herdr and run `echo $EDITOR`. Once that prints your
   editor (it was empty before), `e` will open it.

</details>
