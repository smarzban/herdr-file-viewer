# Usage guide

This guide explains each viewer feature. See the [keys reference](keys.md) for exact keys and mouse
gestures, [summoning](summoning.md) to open the viewer, and [configuration](configuration.md) to
customize it.

- [The tree](#the-tree)
- [Finding a file fast](#finding-a-file-fast) (incl. [Searching file contents](#searching-file-contents))
- [Open at a known file](#open-at-a-known-file) (incl. [Teach your agent](#teach-your-agent))
- [Viewing a file](#viewing-a-file)
- [Pinned previews](#pinned-previews)
- [Git awareness](#git-awareness)
- [Navigating within a file](#navigating-within-a-file)
- [Annotating files and ranges](#annotating-files-and-ranges)
- [Copying paths and lines](#copying-paths-and-lines)
- [Handing a file off](#handing-a-file-off)
- [Switching worktree](#switching-worktree)
- [In-app help](#in-app-help)
- [Staying up to date](#staying-up-to-date)
- [Using the mouse](#using-the-mouse)

## The tree

The left column is a recursive, expandable directory tree, **rooted at the worktree root** when you
launch inside a git repo, otherwise at the launch directory, or at a directory you choose with
[Open at another directory](summoning.md#open-at-another-directory). If the repo config names a
worktree other than the directory that contains the `.git` entry you opened, that path is ignored
and the tree stays on the launch directory. It honors `.gitignore` (press `i` to
reveal ignored files, or set [`show_ignored = true`](configuration.md) to start with them visible),
and a separate toggle (`.`) hides dot-prefixed "hidden" files and folders when a directory is full
of them. Ignored paths often contain local credentials or generated secrets, so keep the startup
setting off unless you need it; `.git/` itself always stays hidden. The tree's **top border names the root** directory and its
**bottom border shows the current branch**, so you always know *where* and *on what branch* you're
looking.

The layout follows the pane's actual terminal dimensions, including a size adjustment while a
herdr split is opening. It recovers without needing focus or navigation, even if the initial resize
notification was missed; unchanged idle frames are not continuously repainted.

Move the cursor with `↑`/`↓` (or `k`/`j`), expand/collapse a directory with `→`/`←` (or `l`/`h`) or
`Enter`. In the normal tree, `←` on a file or an already-collapsed directory walks to and collapses
the nearest visible parent, so repeated presses climb the tree; it stops at a root child. This also
skips folded segments when [`compact_dirs`](configuration.md) is on. Changed-only (`c`) and status
(`d`) views keep their existing collapse behavior because their directory rows are always expanded.
With the tree focused, press `x` to close every open folder at once; the cursor moves to the top-level
folder that held it (it does nothing in the `c` and `d` views, whose folders are always open).
The tree scrolls to keep the selection in view and sideways for long or deeply nested names. Use `H`
/ `L` when the tree is focused. A scrollbar appears whenever there's more than fits. Narrow or widen
the tree column with `<` / `>`, or drag the divider; the starting split, the tree's side, and a
column cap are all [configurable](configuration.md).

The tree reads each open folder **once** and remembers it, so moving through a folder with thousands
of files stays fast. A file created or deleted outside the viewer therefore shows at the next refresh
point, not on the next keypress. The whole tree is re-read, in a git repository or not:

- when you press `r`, or the pane regains focus;
- when you return from the editor;
- when you switch a file filter (`.` or `i`) or, in a repository, the baseline (`b`) or worktree (`W`);
- when a file is opened by path, such as from the `f` finder or a content search.

Closing and reopening one folder re-reads just that folder. The selected row is also checked on its
own: if its file or folder is gone, moving the cursor onto or off it drops the row, and `e`, `O` and
`R` say so instead of opening anything. The same goes for a row whose folder was replaced by a
symlink, since its path would then lead outside the tree.

On a **deeply nested** layout, the per-segment tree spends most of a narrow column on indentation
and truncates the file names. Set [`compact_dirs = true`](configuration.md) to draw a chain of
single-child directories as one row: `src/main/java/br/com` instead of six rows, each indented two
columns further than the last. The row leads into the deepest directory of the chain, so expanding,
collapsing, and status colors all act on that one, and the chain stops the moment a directory holds
a file or a second entry.

## Finding a file fast

Press `f` to open a **fuzzy finder** over every file in the tree (`.gitignore`-aware). Type to
filter, `↑`/`↓` to move, `Enter` to open, and `Esc` to cancel. This is faster than scrolling the
tree in a large repo. Results use fzf-style scoring: a match inside the file name comes before a
match that needs folder names, and consecutive letters or word starts rank higher (with shorter
paths breaking ties). Confirming from a pinned preview moves focus to the active preview where the
chosen file opens.

The prompt opens immediately while a fresh index is built in the background, so you can type,
backspace, or cancel straight away. A typical project shows results as you type. In a large
directory the title shows `Indexing… N files`, then `Searching…` until the current query's
results are ready. If you press `Enter` before they arrive, the first result of that query opens
once ready; editing the query or pressing `Esc` cancels it, and a query with no matches keeps the
finder open. Reopening the finder scans again, so newly created or removed files are reflected.

The finder includes dotfiles regardless of the tree's `.` filter, honors `.gitignore`, and
excludes `.git`. It does not prune caches or cap the number of files, so on a very large root
(such as a home directory outside any Git repository) results appear only once the whole tree has
been walked — the viewer stays responsive in the meantime.

### Searching file contents

Press `s` when you know text **inside** a file instead. It searches in the background and reports
one row per matching source line as `path:line  excerpt`. Rows appear as they are found, with the
running count in the popup's top-right corner, and typing more or pressing `Esc` stops the search
in progress; `↑`/`↓` select a row, `←`/`→` scroll long rows,
`Enter` opens that file in source view at the line (pressed before any result has arrived, it opens
the first one once it does), and `Esc` leaves the prior selection unchanged.
The query is literal smartcase, like `/`: all-lowercase ASCII is case-insensitive, while any ASCII
capital makes it case-sensitive.

The search takes its scope from `i` when the popup opens. With ignored files hidden it honors
`.gitignore` and Git excludes; with ignored files shown it includes them. The separate `.` toggle
does not limit this search, so dotfiles are included unless ignored, but `.git/` is never searched.
For a bounded, responsive scan it skips files over 1 MiB, binary (NUL-bearing), invalid-UTF-8, and
unreadable files, and retains at most 500 matching lines; the popup says when further matches were
omitted.

## Open at a known file

When an agent, companion plugin, or script knows the path and optional line, it can start the viewer
at that location. Interactive browsing through `f`, `:`, and the tree remains unchanged.

The launch **open target** is a path under the tree **root** (repo-relative is the usual form;
absolute paths under the root are also accepted), optionally with a 1-based line. This is the same
shape a **line reference** copies with `L` (`src/app.rs` or `src/app.rs:42`). Every successful open
shows a short status notice (`Opened path`, `Opened path:N`, or `Opened path:A-B`).

A **range** form (`src/app.rs:10-20`) also:

- jumps to the **start** line
- paints a soft highlight on lines 10-20 for about **1 second**

Path-only and single-line opens do not use that highlight (scroll + notice is enough).

Two ways to pass it (the flag wins if both are set):

| Input | Example |
| --- | --- |
| CLI flag | `file-viewer --open src/app.rs:42` |
| Environment | `FILE_VIEWER_OPEN=src/app.rs:42` |

### Companion or agent (usual case)

Ask an agent (or a small companion plugin) to open a place in the **file viewer** instead of
pasting a path into chat. Once the agent knows how (see [Teach your agent](#teach-your-agent)
below), natural requests work when it can resolve a real path:

- "Open the file that's breaking in the file viewer." (needs an error/log in context)
- "Show me line 210 of `src/app.rs` in the file viewer."
- "Open `handle_finder_click` in the file viewer."
- "Show me the `render` function in the file viewer."
- "Open the failing test at `tests/tree.rs:149`."
- "Jump to this range in the viewer: `src/controller/finder.rs:141-150`."

The agent resolves that to a repo-relative `path` or `path:line` (or range), then launches the
viewer with `FILE_VIEWER_OPEN` (legacy `HERDR_FILE_VIEWER_OPEN` is also accepted; no fuzzy-finder
key-scripting). You get a Files pane on that
file, content loaded, viewport on the line. If the pane is too narrow to show the content column
(tree-only layout), the viewer **zooms** the file automatically, as it does when you confirm the
fuzzy finder in a narrow split.

### Teach your agent

Agents do **not** know this behavior by default. This repository includes a [ready-to-copy agent
skill](../skills/file-viewer/SKILL.md) with the target-resolution, launch, and conversation
rules. Use it where your agent runner supports skills, or paste the short block below into your
project's `AGENTS.md` (preferred because every agent reads it) or `CLAUDE.md` so "open in the file
viewer" means something concrete:

````markdown
## File viewer (file-viewer)

When the user asks to open something "in the file viewer" / "in Files":
1. Resolve to a repo-relative path (and line if known) from errors, grep, chat, or a line reference.
2. Launch (do not key-script the TUI):

In Rex (`REX_SESSION` or `REX_BLOCK` is set):

```bash
rex split --shell=none --split right --cwd "$HOME" --label Files \
  --env "FILE_VIEWER_ROOT=$repo" \
  --env "FILE_VIEWER_OPEN=<path>[:line]" \
  -- file-viewer
```

In herdr (`HERDR_ENV` is set):

```bash
herdr plugin pane open \
  --plugin herdr-file-viewer \
  --entrypoint file-viewer \
  --placement split \
  --direction right \
  --focus \
  --env "FILE_VIEWER_OPEN=<path>[:line]"
```

Examples: `src/app.rs`, `src/app.rs:42`, `src/app.rs:10-20`. Treat the target as one data value,
not shell source: prefer a structured argv or process API, or shell-escape it before assigning and
expanding it only within double quotes.

In herdr, the viewed root comes from the focused herdr pane's working directory (resolved to that
repository's worktree top level), so an agent's own `cd` does not move it. To point it at a
particular repository, add `--env "FILE_VIEWER_ROOT=$repo"` with the repository's **absolute**
path (a relative or missing path is ignored). Do not add `--cwd` to the herdr launch:
herdr resolves the pane's relative command against it, so it fails outside a built plugin checkout
and silently runs that checkout's binary inside one.

The Herdr pane command applies to Linux, macOS, and WSL. On native Windows preview, the Files action
cannot accept an open target, so use WSL for this flow or, if the binary is on `PATH`, run
`file-viewer.exe --open "<target>"` in a terminal devoted to the viewer. Outside Rex and herdr,
with the binary on `PATH`: `file-viewer --open <path>[:line]`.
````

Without that instruction or an equivalent skill, the agent has no standard way to discover `--open`
or `FILE_VIEWER_OPEN` from a request such as "open it in the file viewer."

### Run the binary yourself

Useful for a local `cargo run`, a shell alias, or a Windows-style `pane run`:

```bash
file-viewer --open src/app.rs:42
# or
FILE_VIEWER_OPEN=src/app.rs:42 file-viewer
# path only (open at the top of the file)
file-viewer --open docs/usage.md
```

### Round-trip with the viewer

Copy a location with `L` (a `path:line` or `path:start-end` line reference), then later pass that
string as `--open` or `FILE_VIEWER_OPEN` to land on the same place.

### When the path is wrong

A missing file, a non-file, or a path outside the tree root does **not** crash the viewer: it still
opens, shows a short notice (e.g. `Could not open …`), and leaves the tree selection unchanged.

This is launch-only. It does not retarget a Files pane that is already running; open a fresh pane
(or close and reopen) when you need a new target.

## Viewing a file

The content pane shows **the right view for each file, automatically**: by default a changed file
shows its **diff**, a markdown file **renders**, and anything else is **syntax-highlighted** content
with line numbers. Set [`changed_file_view = "content"`](configuration.md) if changed files should
start in their normal file-type view instead (rendered Markdown or syntax content); deleted paths
remain diff-first because no file content remains to display.

- **Cycle the view** with `v` to override the automatic choice (e.g. see a changed markdown file's
  raw source instead of its diff).
- A changed file can also show a **full-file diff**: the whole file with line numbers and the diff
  shown inline.
- **Scroll** the content in all four directions once it's focused (`Tab` to it, then the arrows or
  `h`/`j`/`k`/`l`). Prose (markdown / plain text) wraps; diffs and code keep their original lines so
  columns stay aligned. Press `w` to toggle wrapping, or for rendered markdown to switch between the
  fit-to-pane view (wide tables sized to fit, over-long cells shown as `…`) and a wide view that
  renders tables at full width and scrolls sideways.
- **Zoom** with `z` to hide the tree and read the file across the full pane; press again (or
  `q`/`Esc`) to restore the split. You can also **double-click the content pane title** (the
  filename on the top border) to toggle the same zoom without the key.
- **Full-screen** with `Z` (Shift+`z`) to open the file *and* zoom the viewer's herdr pane to fill
  the whole terminal. The file takes over the entire screen, not just the split. `Z` again (or
  `Esc`/`q`/`z`) returns to the split.

Rendering is **delegated** to `glow` (markdown), `delta` (diffs), and `bat` (syntax); when a
renderer isn't installed the viewer falls back to plain text with a short notice. See
[external renderers](renderers.md).

## Pinned previews

Press `p` on a settled file preview to keep a **frozen in-memory snapshot** beside the file you
continue browsing. The snapshot is session-only: it does not reread the file, change after `r`, or
follow later renders. Press `p` again on the same file to unpin it; press it on a different settled
file to replace the reference. A directory, an empty tree, or a preview still rendering cannot be
pinned.

Every pin carries its **captured origin**, the branch or detached state it was taken on, in its
title, as `Pinned: [main]`. The captured path is not in the title; it would clip the origin away on
a narrow pane, and `y`/`Y` copy it anyway. When the pin comes from a **different worktree** than the
one you are viewing, the title names that worktree too, as `Pinned: [main @ other-checkout]`, so a
foreign reference can never be mistaken for a local one. A pin from the worktree you are already in
names no worktree, since repeating it buys nothing. It therefore **survives a worktree switch** and
remains useful even if its old worktree is no longer selected: after such a switch the same pin
starts naming the worktree it came from. While the pin is focused, `y` copies its **captured repo-relative path** and
`Y` its **captured absolute path**; neither operation reads the current tree or the old file again.

With the tree visible, `Tab` cycles focus **tree → active preview → pinned preview → tree**. In
tree-hidden zoom the cycle is active preview then pinned preview. The pinned and active previews
have separate scroll positions and searches are independent: arrows, paging, `/`, and `n`/`N`
operate only on the focused preview. On a narrow pane, pinning never takes a pane away: the tree
and active preview retain the no-pin layout, the hidden pin persists, and the active preview says
`Pinned: <path> — widen to view` until there is room for both **40-column floor** previews. `Tab`
then visits only the visible tree and active preview.

The reference is display-only. Actions that need the live selection, including `Enter`, `:`, `e`,
`L`, `O`, `R`, `a`, `A`, `v`, `D`, `w`, and `Z`, are **unavailable from the pinned preview** and
show a short notice; `Tab` to the active preview or tree to use them. This keeps a frozen reference
from silently acting on a newer tree selection.

Use `{` / `}` to shrink or grow the pin in 5-point steps (20-80%) without moving the tree/content
split. They move the **preview divider** between the pinned and active previews and do nothing when
there is no pin. You can also **drag the preview divider** with the mouse; it is separate from the
outer tree/content divider (`<` / `>`). Each preview has its own scrollbars, which you can drag or
press just as you would the active content scrollbar.

## Git awareness

The tree includes git status:

- **Status markers**: each file carries its git-status letter: `M` means modified, `A` added, `D`
  deleted, and `?` untracked. A directory containing any change carries a `●`. They're **colored**
  so changes read at a glance (changed files and dirty folders red, new files green), with the glyph
  as a non-color cue so status survives a colorblind palette or a non-default terminal theme.
  They appear in the full tree from startup: working-tree status takes precedence, with changes
  against the active baseline filling in committed branch changes. Pressing `c` only filters the
  rows; it is not needed to populate markers. `b` updates these baseline markers too.
- **Changed-files-only filter**: press `c` to restrict the tree to files changed against the active
  baseline (`b`). This helps when reviewing a whole branch (merge-base) or only uncommitted work
  (`HEAD`).
- **Step through the changed files**: press `]` / `[` to jump the tree cursor straight to the next
  or previous changed file, wrapping at the ends with a notice. It walks whichever set the tree is
  filtered by, either the working-tree status while `d` is on or the baseline-aware set behind `c`
  and `b`. It follows the tree's top-to-bottom order and expands a collapsed directory when the next
  changed file lives inside one, so it works in the full tree as well as under `c`. It stays inside
  the tree you have filtered to: a changed file hidden by `.` (hidden files) or `i` (gitignored) is
  skipped rather than revealed, so the jump never switches a filter off behind your back. This is
  `n`/`N` for the tree: reviewing a branch is a walk over the changed files, and in a deeply nested
  repo that walk is otherwise a long run of `j` presses past directory rows.
- **Open folders to new changes**: set [`expand_changed = true`](configuration.md) and the tree
  opens the folders of every file with uncommitted changes at launch, and of each newly changed file
  as refreshes land. A folder you collapse stays closed until a different file inside it changes.
- **Start on the changed files**: set [`changed_only = true`](configuration.md) and the viewer
  launches with `c` already on, so the tree shows only what the active baseline changed. `c` still
  toggles back to the full tree; outside a git repository the key is ignored.
- **Git-status mode**: press `d` to filter the tree to **current working-tree status only**
  (modified, staged, untracked, and deleted, independent of baseline) and force working-tree diffs
  in the content pane. On a directory, that means a unified diff of all tracked changes under it.
  Press `d` again to leave. Mutually exclusive with `c` (turning one on turns the other off).
- **Diff baseline**: press `b` to switch what "changed" and the normal/file-cycle diffs compare
  against, either the merge-base of your branch or `HEAD`. While git-status mode (`d`) is on,
  content stays working-tree; `b` still updates the stored baseline for when you leave `d` or use
  `c`.
- **Diff presentation**: in a changed file's Diff or FullDiff view, press `D` to cycle Delta's
  unified output, Delta side-by-side output, and plain unstyled git diff. Side-by-side is applied
  only when the configured diff renderer is Delta; custom renderers remain unchanged. The setting
  is presentation-only and does not change the selected baseline or git data.
- **Refresh**: the viewer re-reads the tree and git status automatically when the pane regains
  focus, so a merge, pull, or commit you make elsewhere shows up on its own. The open file reloads
  too when it was edited, its git status changed, or, for a diff, HEAD moved (a partial commit, an
  amend), keeping your scroll position and search. If its view changes (a committed file goes from
  diff to content) it starts from the top. An unchanged file is not re-rendered, and the reload
  waits for the next refresh while an `L` line selection (or the note being added to it) is open. If
  the file was deleted or left the filter meanwhile, the lines you are selecting stay on screen, and
  the pane moves on to the tree's new selection as soon as the selection or note closes. There is no
  background watcher: focus is the refresh point (see [The tree](#the-tree) for what else re-reads
  folders). `r` forces a full refresh on demand, which also returns the preview to the top. Git runs
  in the background for these refreshes, so in a large repository the markers, the `c` and `d` filters
  and the branch name follow a moment later while you keep working. A pin made in that moment waits
  for the branch name. If git hangs, `r` asks again without waiting for it; without that it is given
  up after 30 seconds.
- **Submodules**: in a superproject, git status and diffs report changes to submodule commits and
  skip modified or untracked files inside submodule worktrees (this command-line policy also takes
  precedence over per-submodule `submodule.<name>.ignore` settings). Open a submodule directly as
  the viewer root to review changes inside it.

Git is read through the system `git` CLI (read-only subcommands only). Without git on `PATH`, the
viewer still opens, but the status markers, filter, baseline, and diffs are degraded. See
[install](install.md). git 2.39 (Apple's Xcode git) is supported.

## Navigating within a file

- **Go to a line**: press `:` and type a line number to jump the content pane straight there. In a
  rendered-markdown or diff view it switches to the line-numbered content view to make the jump;
  out-of-range clamps to the last line.
- **Search in the file**: press `/` to search the open file's content. Every match highlights as you
  type, `Enter` commits, and `n` / `N` cycle through matches (wrapping at the ends). Smartcase makes
  a lowercase query match any case; add a capital to make it case-sensitive. Search works in every
  view (code, markdown, or diff). `Esc` clears it and restores your scroll.

## Annotating files and ranges

Annotations are read-only notes for the **current viewer session and root**. They start empty on
launch, stay in memory only, and never modify files or git state.

Annotated files show `@` in the tree's reserved prefix column (alongside any git marker) and before
the applied content title. Unselected annotated filenames use a subtle background; line/range
targets use the same background on extant lines in the source/content view, including a one-cell cue
for a blank line. Rendered Markdown and diff views keep the file/title `@`, but do not color numeric
line targets because transformed output has no trustworthy source-line mapping. Active line-select,
mouse selection, and search highlighting take precedence: cyan replaces the persistent background,
while the current line-select marker or current search match retains it with reversed bold emphasis.
Closing the active state reveals the persistent annotation background again.

- **Add to a file**: select a file and press `a`, type the note, then press `Enter` to save or `Esc`
  to cancel. Directories cannot be annotated.
- **Add to lines**: focus the content pane, press `L`, select a line/range, then press the
  line-select-local `a`. The target is captured as a root-relative file plus the normalized
  inclusive line/range; canceling the editor restores the exact selection.
- **Edit, delete, or clear**: press `A` for the annotation overview. Move with `↑`/`↓` or `j`/`k`,
  edit with `Enter`/`e`, delete one with `d`, or press uppercase `D` once to clear all immediately.
  `Esc`/`q` closes the overview.
- **Copy all**: press `y` in a non-empty overview. The deterministic, path/range-ordered export goes
  through OSC 52 and the overview closes; copying does not remove annotations.

Saving normalizes every run of Unicode whitespace or control characters to one ASCII space and
trims both ends. If that leaves the note empty, the editor stays open and shows a validation error;
the annotation is not added or changed.

A worktree switch (re-root) also clears all annotations, because their targets belong to the old
root, so it raises the same confirm quitting does (`y` copies them and switches, `Enter` switches
and discards, `Esc` cancels the switch and stays put). A failed switch or a same-root no-op changes
nothing and never confirms, since neither would lose anything. Closing and relaunching the viewer
always starts with an empty annotation store.

Because annotations live only for the session, anything that would discard them confirms first
rather than losing them to a stray key: quitting (`q`) and switching worktree (`W`) both raise it.
The dialog lists what would be lost, in the same rows the overview uses (the first eight, then
`+N more`, so it stays glanceable on a short terminal):

- **`y` copies them and continues**, which is usually where you were headed anyway: it writes the
  same `<file-annotations>` block the overview's `y` does, so you land ready to paste. If the
  clipboard write fails, the dialog stays open with the error rather than continuing and destroying
  what `y` promised to save.
- **The action's own key continues and discards them**: `q` when quitting, `Enter` when switching
  worktree (matching the picker's own confirm key).
- **`Esc` cancels**, returning to the viewer with the annotations intact. On a switch this cancels
  the switch itself, not just the discard.

The confirm only appears when the store is non-empty, so it never interrupts a session that did not
use annotations. Backing out of zoom with `q` is not a quit and raises no confirm. Set
`confirm_discard = false` in the config to skip it and discard immediately.

The exact concise copy format is:

```text
<file-annotations>
- README.md -> Clarify the fallback.
- src/app.rs:42 -> Explain the ignored result.
- src/controller/mod.rs:42-47 -> Why is this guarded twice?
</file-annotations>
```

File-level entries omit the line field, so ` -> ` (not `:`) separates the reference from the note:
the reference keeps its greppable `path:line` shape, and because `>` is escaped in both paths and
notes, the arrow is unambiguous even when a note contains a colon. Notes and paths escape `&`, `<`,
and `>` so the single outer wrapper cannot be spoofed; the copied block has no heading, blank lines,
root path, or trailing newline.

## Copying paths and lines

- **Copy a path**: `y` copies the selected file's **repo-relative** path (e.g. `src/app.rs`); `Y`
  copies its **absolute** path, which is useful for pasting into a prompt, command, or agent.
- **Copy a line reference or content**: with the content pane focused (or zoomed), `L` enters
  **line-select mode**. `Enter` copies a repo-relative reference like `src/app.rs:42` or
  `src/app.rs:42-58`; `y`/`Y` copy the selected line content itself. A mouse click-drag selects text
  character-by-character.

Both use the terminal's **OSC 52** clipboard escape, so the copy travels through herdr (and SSH) to
your real clipboard with no extra tooling. The [keys
reference](keys.md#copy-a-line-reference-or-line-content-l) explains how to extend a selection, how
wrapped views behave, and the OSC 52 caveat.

## Handing a file off

The viewer is read-only. It hands a file to another tool for external actions:

- **Edit** (`e`): open the selected file in the editor you set as `editor` in
  [config.toml](configuration.md) (or, with none set, your `$EDITOR`). The viewer suspends, runs the
  editor, and resumes when it exits. See [opening in an editor](keys.md#opening-in-an-editor).
- **Open with default app** (`O`): hand the file or directory to the OS default application (an
  image opens in the system viewer, and so on). The viewer keeps running. A binary file the viewer
  can't show (an image, a PDF, an archive) displays a placeholder that points here.
- **Reveal in file manager** (`R`): open Finder / Explorer / a Linux file manager with the entry
  highlighted where supported, so you can drag it out (e.g. into Slack).

All three are read-only hand-offs; the viewer never modifies a file itself. The `open` / `reveal`
commands are [configurable](configuration.md).

## Switching worktree

Press `W` to re-root the viewer at **another git worktree** of the repo without relaunching. It
opens a picker that marks the current worktree and pre-selects the one a herdr agent is working in,
so you can jump straight to an agent's checkout. `↑`/`↓` move, `Enter` switches, `Esc` cancels.
Read-only: it changes only *what you're viewing*, never the branch or any files. When herdr does not
answer within 5 seconds, the picker opens without the agents.

## In-app help

`?` opens **What's New** first in the view-only **help overlay**, followed by **Keybindings**
(every action's config-var name, effective keys, and description, marking your customizations),
**Settings** (your effective configuration), and **About** (version, repo, license, and update
status). While it is open, `Tab` / `→` moves to the next section, `Shift`+`Tab` / `←` to the
previous, and `1`-`9` jumps to a section. `j`/`k` and `↓`/`↑` scroll, the mouse wheel scrolls,
and clicking a tab selects it. `?` closes the overlay like `Esc` / `q`. A `? help` hint rides
the content pane's bottom border so the overlay is discoverable without already knowing the key.

## Staying up to date

The viewer can show an advisory status row for a newer release or project spotlight. `?` opens
**What's New** first; `u` dismisses the whole advisory status row for this session and remembers
the current spotlight across launches. The same spotlight stays hidden from the status row until
its title or body changes; release notices can return next session while you are still behind.
**What's New** remains readable, including dismissed spotlight details. Installing a promoted
project does not dismiss its spotlight: the viewer does not inspect installed applications.

The safe-to-delete `spotlight-dismissal.json` file lives beside `update-check.json` in the viewer's
cache directory (`$XDG_CACHE_HOME/file-viewer`, default `~/.cache/file-viewer` on Unix;
`%LOCALAPPDATA%\file-viewer` on Windows). It remembers only the last explicitly dismissed
spotlight; deleting it allows that spotlight to appear again. If saving fails, `u` still hides the
row for the current session.

The advisory content is display-only and never installs, opens, or copies anything. Control remote notices with
[`update_check`](configuration.md).

## Using the mouse

The mouse is additive and on by default: click a tree row to select it, double-click to
open/expand (set [`double_click_file`](configuration.md) to `"open_with_app"` or `"open_in_editor"`
to hand files off on double-click while folders keep expand/collapse), use the wheel to scroll, drag
a scrollbar or the divider, and drag over content text to select-and-copy without any mode.
Character selection follows terminal cell width, so full-width CJK text selects at the same boundary
you see on screen. The full gesture table is in the [keys reference](keys.md#mouse).
`Shift`+drag is deliberately left to your terminal's own native selection.
