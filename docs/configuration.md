# Configuration

An optional TOML config file lets you override the editor, the renderer/opener commands, startup
view and tree preferences, and the keybindings. The viewer treats the file as **read-only input**
and never writes it. Edit it in your own editor and relaunch to apply changes; there is no in-app
settings editor. The `?` help overlay's **Settings** section shows each effective value after
config, environment, and default precedence. It does not list the renderer commands (`markdown`,
`diff`, `syntax`), which remain in this file.

**Quick start.** A fully commented [`config.example.toml`](../config.example.toml) in the plugin
folder documents every setting. Under herdr, `herdr plugin config-dir herdr-file-viewer` prints the
directory for the live file. Copy the example there as `config.toml`:

```bash
cp "$(herdr plugin list --json | jq -r '.result.plugins[]|select(.plugin_id=="herdr-file-viewer").plugin_root')/config.example.toml" \
   "$(herdr plugin config-dir herdr-file-viewer)/config.toml"
```

If `jq` is unavailable, run `herdr plugin list` to see the plugin folder in brackets. Then run `cp
<plugin-folder>/config.example.toml "$(herdr plugin config-dir herdr-file-viewer)/config.toml"`.

Uncomment the settings you want, then relaunch. Copying the file unchanged has no effect because
every setting is commented out. **Rename the copy to `config.toml`** because the viewer never reads
`config.example.toml`.

## File location

When run under herdr, the config lives at `$HERDR_PLUGIN_CONFIG_DIR/config.toml`. herdr provides
that directory; on Linux it is `~/.config/herdr/plugins/config/herdr-file-viewer/`, so the file is
that path plus `config.toml` (the herdr plugin id stays `herdr-file-viewer` for zero-migration
updates). Run standalone or in Rex (outside herdr), it checks
`$XDG_CONFIG_HOME/file-viewer/config.toml`, defaulting to
`~/.config/file-viewer/config.toml` when `XDG_CONFIG_HOME` isn't set (falling back automatically to
the legacy `herdr-file-viewer/config.toml` path if the new file does not exist). On **Windows**,
where neither `XDG_CONFIG_HOME` nor `HOME` is set, that resolves to
`%USERPROFILE%\.config\file-viewer\config.toml` (with the same legacy fallback). A missing file is
normal, and every key falls back to its default.

Print the herdr-managed directory at any time with `herdr plugin config-dir herdr-file-viewer`. The
path has to resolve to an **absolute** location: a config file is trusted input (it can set the
`editor` command), so a path that would resolve relative to the working directory is refused rather
than sourced from whatever repository you happen to have open.

## Precedence

A config key always wins. Only two keys have an environment-variable fallback between the config key
and built-in default: `editor` (`$EDITOR`) and `update_check`
(`$FILE_VIEWER_NO_UPDATE_CHECK`, or legacy `$HERDR_FILE_VIEWER_NO_UPDATE_CHECK`). These two use a `config > env > default` chain. Every other
key (`markdown`, `diff`, `syntax`, `open`, `reveal`, `hide_dotfiles`, `show_ignored`,
`compact_dirs`, `expand_changed`, `changed_only`, `changed_file_view`, `baseline`,
`confirm_discard`, `scroll_lines`, `double_click_file`, `tree_width`, `tree_position`, `tree_max_cols`,
`open_direction`, `preview_max_lines`, `preview_max_kib`) has no applicable environment variable; for those it's
`config > default` only.

## Keys

```toml
# ~/.config/file-viewer/config.toml (or the herdr-provided path above)

editor = "code --wait"      # command to open a file with `e` (overrides $EDITOR)

markdown = "glow -s dark -w 0 -"   # override the markdown / diff / syntax renderers
diff = "delta"                     # (defaults: glow / delta / bat)
syntax = "bat --color=always --style=numbers --paging=never --file-name={name} -"

open = "xdg-open"           # override the `O` open-with / `R` reveal-in-file-manager commands
reveal = "nautilus"

hide_dotfiles = false       # true to hide dotfiles at startup (the `.` key still toggles)
show_ignored = false        # true to show gitignored files at startup (the `i` key still toggles)
compact_dirs = false        # true to draw a chain of single-child dirs as ONE row (src/main/java)
expand_changed = false      # true to open the folders of files with uncommitted changes
changed_only = false        # true to start on the changed-only tree (the `c` key still toggles)
changed_file_view = "diff"  # changed files start in "diff", or use normal "content" by file type
baseline = "base"           # force startup diff baseline: "base" or "head" (omit for context-smart default)
update_check = true         # false disables all remote requests and their display
confirm_discard = true      # false to discard annotations without confirming (on quit / worktree switch)
scroll_lines = 3            # mouse-wheel step (content/search/help), a 1 to 10 scale: 1 slow · 3 medium · 6 fast · 10 max
double_click_file = "activate" # double-click on a file in the tree: "activate" (zoom), "open_with_app" (`O`), or "open_in_editor" (`e`)
tree_width = 30             # tree column's share of the viewer pane, percent 20-80 (content takes the rest)
tree_max_cols = 30          # HARD CAP in columns; the SMALLER of this and tree_width% wins (raise both to widen)
tree_position = "left"      # which side the directory tree sits on: "left" (default) or "right"
open_direction = "right"    # which way the summon key splits your pane: "right" (default) or "down"

preview_max_lines = 10000   # show at most this many lines before a truncated preview (100–100000)
preview_max_kib = 1024      # ...or this size before truncating, in KiB (1024 = 1 MB; 64–65536)
```

`update_check` governs release details and project spotlights. `false` disables all remote requests
and their display. When the key is unset, `$FILE_VIEWER_NO_UPDATE_CHECK` (or legacy
`$HERDR_FILE_VIEWER_NO_UPDATE_CHECK`) also disables it.
No separate spotlight setting exists. Pressing `u` remembers the current spotlight across launches
without disabling release notices; see [Staying up to date](usage.md#staying-up-to-date).
The system `curl` is optional: without it, document retrieval is unavailable without an error.

`changed_file_view` controls only the automatic initial view for Git-changed files. Its default,
`"diff"`, preserves the existing diff-first policy. Set it to `"content"` to apply the same normal
file-type policy used by unchanged files: Markdown opens rendered, while source and text files open
in syntax content. Deleted paths remain diff-first because they have no on-disk content to render.
This does not force raw source for Markdown. The `v` cycle still includes compact and full-file diff
views, and the setting does not change Git status markers, changed-only filtering, the active
baseline, git-status mode (`d`), or `D`'s unified/side-by-side/plain diff presentation. Values are
trimmed and case-insensitive; an unrecognized value falls back defensively to `"diff"`.

`baseline` selects only the initial Git **diff baseline**. Set it to `"base"` to compare the full
body of work since the base branch's merge-base, or `"head"` to compare working-tree changes only.
When omitted or unrecognized, the viewer keeps its context-smart default: base on a feature branch
or worktree, `HEAD` on the default branch. The `?` Settings section shows the baseline actually
selected at startup, including that context-smart result. The `b` key still toggles between the two
baselines during the session. This does not enable git-status mode (`d`) or change any tree filter.

`double_click_file` chooses what double-clicking a **file** row in the tree does: `"activate"` (the
default: open the file in zoom mode, same as `Enter`), `"open_with_app"` (hand off to the OS default
application, same as `O`), or `"open_in_editor"` (hand off to the external editor, same as `e`).
Folders always keep expand/collapse regardless of this setting, and keyboard keys (`Enter`, `O`,
`e`) are unaffected. Values are trimmed and case-insensitive; an absent or unrecognized value falls
back defensively to `"activate"`.

`tree_width` and `tree_max_cols` **together** decide the tree's startup width, and the **smaller of
the two wins**: the tree is drawn at `min(tree_width% of the pane, tree_max_cols)`. So if you set
`tree_width = 50` and nothing changes, `tree_max_cols` (default 30 columns) is capping it: raise
`tree_max_cols` too, or set it high to switch the cap off. The cap is a **column** count, not a
percent; it exists so a full-terminal tab or a wide monitor gives the extra room to the content pane
instead of a mostly-blank tree (it only bites past ~100 columns). `tree_position` puts the tree on
the `left` (default) or `right`. All three set the **startup** split inside the viewer's own pane
(not the herdr pane, which the host decides); you can still resize live with the grow/shrink keys or
by dragging the divider, and an explicit resize lifts the cap.

`open_direction` is the one layout key that *does* reach the herdr pane. It chooses which way the
summon action splits the pane you invoke it from: `"right"` (the default, with the viewer beside
your work) or `"down"` (viewer underneath, terminal keeping the top half). `"bottom"` is accepted as
a synonym for `"down"`; values are trimmed and case-insensitive, and anything unrecognized falls
back to `"right"`. It also sets where the split from `open-file-viewer-at` goes. Two scoping notes:
the **tab** actions (`open-file-viewer-tab`, `open-file-viewer-at-tab`) ignore it, because a tab has
no direction; and the launcher reads it at summon time, so it applies to the **next** viewer you
open, not to one already on screen. See [Summoning the viewer](summoning.md) for the actions
themselves.

`preview_max_lines` and `preview_max_kib` cap how much of a file the content pane shows: a file is
displayed in full until it exceeds **either** cap, then the pane shows a truncated preview with a
`⚠ Truncated preview` notice (the same bound also applies to a large diff). Truncation fires on
whichever cap is hit **first**. For typical source code the **line** cap bites first; the **size**
cap (in KiB, `1024` = 1 MB) mainly guards minified or generated files (bundles, big JSON, logs) and
also bounds how much is ever read from disk, so a giant or hostile file is never slurped whole. Raise
either to view bigger files (`preview_max_lines` up to `100000`, `preview_max_kib` up to `65536` =
64 MB); both clamp into range, and a very large value can make the pane slower to render.

One caveat for **diffs**: a diff is additionally bounded at ~4 MB by the git-capture step, independent
of `preview_max_kib`. So raising `preview_max_kib` above ~4 MB widens how much *file content* is shown
but not how much of a very large *diff* is (a diff past that bound is shown up to ~4 MB).

`compact_dirs` changes the tree's **shape**, not what it shows. With it on, a chain of directories
that each hold nothing but one subdirectory is drawn as a single row, such as `src/main/java/br/com`
instead of six rows, each indented two columns further than the last. The row leads into the deepest
directory of the chain, so expanding, collapsing, status colors, and the changed-file jump all act
on that one. A chain stops the moment a directory holds a file or a second entry, and it follows
what the tree is currently *showing*: a directory whose other entries are gitignored (or hidden,
under `.`) folds like the single-child directory it appears to be.

It is off by default because the trade depends on the repo. On a deep Java/Maven or nested monorepo
layout, where the per-segment tree spends most of a narrow column on indentation and truncates the
file names that matter, it wins outright. On a shallow repo it mostly costs you the 1:1 "one row is
one directory" reading of the tree. Turn it on if your paths are deeper than your pane is wide.

One small behavior difference: deciding whether a row folds means peeking inside directories the
tree has not opened, so a compacted tree remembers which directories fold instead of re-checking
every frame. That is refreshed together with the folder listings, at the same
[refresh points](usage.md#the-tree): `r`, regaining focus, returning from the editor, switching the
baseline, worktree, or a file filter, and opening a file by path. Reopening a folder re-checks the
rows inside it. Until then, a row can keep folding past a file created outside the viewer.

`expand_changed` opens the folders above every file with **uncommitted changes** (the working-tree
status that `d` shows, not the `b` baseline), so new work is on screen without expanding anything by
hand. It acts at launch, after a worktree switch, and whenever a refresh (`r`, regaining focus)
finds a file that was not changed before. It only opens folders: it never moves the cursor, changes
a filter, or collapses anything. A folder you collapse stays closed until a *different* file inside
it changes. Off by default.

`changed_only` starts the viewer on the **changed-only tree**, exactly as if `c` had already been
pressed: only the files changed against the active baseline (`b`), and the folders holding them. It
only seeds the starting state. From there `c` turns it off and on, `d` replaces it as usual, and a
refresh or `b` re-filters against the new changed set. A worktree switch (`W`) keeps whatever `c`
state you are in rather than re-reading the key. A launch `--open` target on an unchanged file turns
the filter off so that file can show, as revealing it with `c` on always does. On a checkout with no
changes the tree starts empty, with a notice that `c` shows everything. Outside a git repository the
key is ignored and the full tree shows. Off by default.

`confirm_discard` guards the one piece of state the viewer can lose. Annotations (`a` / `A`) are
session-only, so both quitting (`q`) and switching worktree (`W`) discard them. By default either
raises a confirm listing what would be lost: `y` copies them to the clipboard and continues, the
action's own key continues and discards (`q` to quit, `Enter` to switch), and `Esc` cancels. Set it
to `false` to skip the confirm and discard immediately. It only appears when annotations are
actually held, so leaving it on costs nothing in a session that never uses them. See
[annotating files and ranges](usage.md#annotating-files-and-ranges).

## Command values

Command values (`editor`, `markdown`, `diff`, `syntax`, `open`, `reveal`) are **split into
arguments** without invoking a shell. Whitespace separates arguments, and double quotes group paths
with spaces. The viewer appends the target **path** to `editor`, `open`, and `reveal`. It sends file
**content on stdin** to the renderers (`markdown`, `diff`, `syntax`). A renderer value replaces the
entire default command, so a custom renderer must read stdin and set its own flags. Glow and bat
need a trailing `-`. The viewer replaces `{name}` with the file name.

**Known limitation:** the full-file-diff view derives its line-numbered gutter from the `diff`
command by appending delta's `--line-numbers` flag; if you point `diff` at a tool that rejects
that flag (nonzero exit or spawn failure), the full-file-diff view falls all the way back to
plain, unrendered diff text (with a notice), not just a missing gutter. Renderer timeouts and
other limits aren't configurable.

## Keybindings

A `[keys]` table remaps the viewer's global keys, keyed by **intent name** (the stable snake_case
id of an action, e.g. `refresh`, `nav_up`, `switch_worktree`). Each value is a **key spec**: a
single string, or an array of strings, naming the key(s) that action should answer to. An entry
**replaces** that action's default key set, so list every key you want it to keep.

```toml
[keys]
refresh = "g"               # a single key: `g` refreshes, and the default `r` no longer does
nav_up = ["w", "Up"]        # an array: bind several keys at once (the default `k` is dropped)
switch_worktree = "F2"      # a named key
```

### Every remappable action

These are all the actions you can put in `[keys]`, keyed by intent name, with their default key(s).
The `?` help overlay's **Keybindings** section shows the same list live (and marks the ones you have
customized).

| Group | Intent name (`[keys]` id) | Default key(s) | Action |
| --- | --- | --- | --- |
| **Navigation** | `nav_up` | `Up`, `k` | Move the tree cursor up one row |
| | `nav_down` | `Down`, `j` | Move the tree cursor down one row |
| | `page_up` | `PageUp` | Move up one screenful (content pane when focused, else the tree cursor) |
| | `page_down` | `PageDown`, `Space` | Move down one screenful (content pane when focused, else the tree cursor) |
| | `expand` | `Right`, `l` | Expand the selected directory |
| | `collapse` | `Left`, `h` | Collapse a directory, or walk up from a file/collapsed directory in the normal tree |
| | `close_all` | `x` | Close every open folder in the tree |
| | `activate` | `Enter` | Activate the selection: expand/collapse a directory, or open a file |
| **View & layout** | `open_fullscreen` | `Z` | Toggle full-screen reading of the selected file |
| | `cycle_view` | `v` | Cycle the content pane's view mode |
| | `toggle_focus` | `Tab` | Cycle focus among the tree, active preview, and pinned preview |
| | `shrink_tree` | `<` | Narrow the tree column |
| | `grow_tree` | `>` | Widen the tree column |
| | `shrink_preview` | `{` | Give the pinned preview less horizontal space |
| | `grow_preview` | `}` | Give the pinned preview more horizontal space |
| | `toggle_wrap` | `w` | Force content-line wrapping on or off |
| | `toggle_zoom` | `z` | Hide the tree so content fills the frame, or restore the split |
| | `pin_preview` | `p` | Pin or unpin the settled preview as a reference |
| | `tree_scroll_left` | `H` | Scroll the tree pane left |
| | `tree_scroll_right` | `L` | Scroll the tree pane right, or enter line-select when content is focused |
| **Git & filters** | `toggle_ignore` | `i` | Reveal or hide gitignored files |
| | `toggle_hidden` | `.` | Hide or reveal dot-prefixed (hidden) files and folders |
| | `toggle_changed_only` | `c` | Restrict the tree to changed files (baseline-aware), or restore the full tree |
| | `toggle_status_mode` | `d` | Toggle git-status mode: filter to current working-tree status and show working-tree diffs |
| | `toggle_baseline` | `b` | Switch the diff baseline between base-branch and `HEAD` |
| | `cycle_diff_render` | `D` | Cycle diff presentation through Delta unified, side-by-side, and plain `git diff` (side-by-side applies when the configured diff renderer is Delta) |
| | `refresh` | `r` | Re-read git state and re-render |
| **Open & copy** | `open_in_editor` | `e` | Hand the selected file off to an external editor |
| | `open_with_app` | `O` | Open the selected entry with the OS default application |
| | `reveal_in_file_manager` | `R` | Reveal the selected entry in the OS file manager |
| | `copy_repo_path` | `y` | Copy the selected node's repo-relative path to the clipboard |
| | `copy_abs_path` | `Y` | Copy the selected node's absolute path to the clipboard |
| **Annotations** | `add_annotation` | `a` | Add an in-memory annotation for the selected file |
| | `show_annotations` | `A` | Open the session annotation overview |
| **Search & jump** | `open_finder` | `f` | Open the go-to-file fuzzy finder |
| | `project_search` | `s` | Search file contents across the current project scope |
| | `open_go_to_line` | `:` | Open the go-to-line prompt |
| | `open_search` | `/` | Open the in-file search prompt |
| | `next_match` | `n` | Jump to the next search match (wraps) |
| | `prev_match` | `N` | Jump to the previous search match (wraps) |
| | `next_changed` | `]` | Jump the tree cursor to the next changed file (wraps) |
| | `prev_changed` | `[` | Jump the tree cursor to the previous changed file (wraps) |
| **Session** | `dismiss_update` | `u` | Dismiss the advisory status row for this session; remember the current Spotlight across launches |
| | `switch_worktree` | `W` | Open the worktree picker to re-root at another git worktree |
| | `show_help` | `?` | Open the in-app help overlay (What's New, keys, settings, about) |
| | `close` | `q`, `Esc` | Close the viewer and return to the prior pane |

`Esc` always closes the viewer even if you rebind `close`; you cannot remove that minimum binding
(see below). Keys handled inside a modal are fixed and not remappable. That includes line-select `a`
(add an annotation for the selected line/range), annotation-editor
`←`/`→`/`Home`/`End`/`Enter`/`Esc`, and annotation-overview `j`/`k`/arrows, `Enter`/`e`, `d`,
uppercase `D`, `y`, `Esc`/`q`, as well as the go-to-file finder,
project-content search, and `:` / `/` prompts. Remapping a global
action never changes these local modal keys.

**Bindable keys** are the modifier-free keys the viewer already uses: any printable or shifted
character (`g`, `<`, `{`, `?`, and capitals such as `A`, `D`, and `W` are each their own key), plus the named keys
`Tab`, `Enter`, `Esc`, the four arrows, `Home`, `End`, `PageUp`, `PageDown`, `Space`, `Backspace`,
`Delete`, `Insert`, and `F1` through `F12` (named keys are matched case-insensitively). There are
**no `Ctrl` / `Alt` chords**: a chord never fires a viewer action, so terminal combinations like
`Ctrl+C` always pass straight through.

**Precedence is `config > default`:** a `[keys]` value replaces the action's built-in keys, and any
action you don't list keeps its defaults unless an explicit binding claims one of those default
keys. For example, `refresh = "a"` keeps `a` for Refresh and leaves `add_annotation` unbound;
`show_help = "A"` similarly leaves `show_annotations` unbound. The Keybindings help section shows
such displaced actions as `(unbound)` rather than stealing the user's configured key. The load is
defensive and never crashes the viewer: an
unknown intent name, an unbindable key, or two actions claiming the same key is ignored for those
entries only (their defaults are kept). Invalid TOML in the config (a syntax error, or a wrong-typed
value such as `refresh = 42`) is the same whole-file fallback the rest of the config uses: the viewer
ignores the entire file and falls back to built-in defaults, and the `?` overlay flags that the
config was malformed. Whatever you configure, **`Esc` always closes** the viewer: that floor cannot be
rebound away, so you can never strand yourself (you may still move the `q` Close key or any other
action). Only the global keys are remappable; keys handled inside a modal (including line-select
and the annotation editor/overview) keep their fixed keys.

Shifted characters are distinct bindings, so `p`, `{`, and `}` are valid values for `pin_preview`,
`shrink_preview`, and `grow_preview` respectively; the latter two resize the pinned preview's share
at the preview divider. On Windows, AltGr typing continues to reach whichever character binding you
configure (including a shifted character), rather than being treated as a `Ctrl`/`Alt` shortcut; see
the [AltGr note](keys.md#keys) for the platform-specific input details.

See your bindings in effect any time in the `?` help overlay's **Keybindings** section. It groups
the actions into sections and shows, for each, its config-var name (the `[keys]` id you type to
remap it), its effective key(s), and its description, marking the ones you have customized. The full
default key list lives in the [keys reference](keys.md).
