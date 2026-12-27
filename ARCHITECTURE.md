# Architecture

A high-level map of how `file-viewer` is built, for contributors and for anyone
reviewing the implementation. It's a focused crate, so this stays brief.

## The shape: one in-process TUI owning both columns

The viewer is a **single process** that draws *both* the directory tree (left) and the content
pane (right) inside one [ratatui](https://ratatui.rs) frame. It is **not** composed of multiple
herdr panes: herdr opens it as one split pane and the viewer owns the whole rectangle. This
keeps focus, layout, and keyboard routing entirely in-process (no cross-pane IPC for the core
UX), at the cost of drawing the two-column layout ourselves.

The crate is a **library + a thin binary**: `src/main.rs` dispatches on `open_target::parse_args`
(launch-decision modes print a decision for the shell scripts, `--open-direction` prints the
resolved `open_direction` for them, `--pick-root` runs the root-picker popup; otherwise
`lib::run(open_flag)`).
Everything testable — including argv parsing — lives in the library modules.

## Components

Each module has one responsibility; the side-effecting ones sit behind traits so the controller
is unit-testable with stubs.

| Module | Responsibility |
| --- | --- |
| `host` | The herdr boundary: parse the injected `HERDR_PLUGIN_CONTEXT_JSON` launch context, degrading to `{ cwd }` on anything malformed (never panics), then layer an explicit `FILE_VIEWER_ROOT` (legacy `HERDR_FILE_VIEWER_ROOT`; absolute, existing directory; set by the root picker or an agent) over the invoking pane's cwd. |
| `context` | The normalized `LaunchContext` the host hands to the resolver. |
| `root` | Resolve the tree root (git worktree top-level, else cwd) and git-presence; the re-root engine re-resolves the root and rebuilds the tree + git services in place when you switch worktrees. |
| `git` | Read-only git queries: status, baseline selection, changed-set, and per-file and folder diffs that can be abandoned part-way. The **only** module that shells out to `git`, and only with read-only subcommands. |
| `herdr` | The herdr CLI seam (`$HERDR_BIN_PATH`): read-only queries (list git worktrees / which workspaces have an active agent) plus a best-effort host **layout** command (`pane zoom --current --on`/`--off`, the `Z` full-screen toggle). Neither touches file or git state; an absent or failing herdr, or one that takes over 5 seconds, degrades gracefully (git-only picker; in-pane zoom only). The root picker waits without a limit, because the pane it asked for can still open. |
| `rex` | The Rex terminal host seam (`$REX_BIN`, `PATH`, or macOS `Rex.app` bundled CLI; always `--autostart=false`): host environment detection (`HERDR_ENV` vs `REX_SESSION`/`REX_BLOCK` vs standalone), `Z` full-screen block zoom (`rex zoom --on`/`--off`), and bounded `W` worktree overlay queries (`block ls`, `program_status`, `process`/`pwd`) for live agent badges and pre-selection. |
| `setup_rex` | `file-viewer setup rex`: validates Rex API revision and `keymap --json` conflicts, writes the managed `file-viewer.lua` module (4 native Rex actions + shortcuts) and `require` line beside `init.lua` (migrating any legacy managed `herdr-file-viewer.lua` in place), verifies with `rex config check` (restoring every modified file byte-for-byte on error), reloads Rex, and supports `--check` and `--uninstall`. |
| `worktree` | Enumerate the repo's git worktrees (`git worktree list --porcelain`) and overlay herdr's agent-active workspace + per-row agent status, feeding the switch-worktree picker. |
| `tree` | The rooted, `.gitignore`-aware file tree: filters (gitignored, changed-only, hidden/dotfiles), cursor, expansion, status markers, and the `]` / `[` changed-file jump. Optionally folds a chain of single-child directories into one row (`compact_dirs`). A folded row has to look inside a **collapsed** directory, which the tree never opens otherwise, so foldability is answered by a two-entry probe rather than a listing. Directory listings and fold answers are both memoized, so moving the cursor or redrawing a frame reads no directory. All of it is dropped when the controller re-reads the world (launch, `r`, focus-gain, editor return; repo or not), when a new changed-set lands (`b`, a worktree switch's off-thread status), when the `.` or `i` filter changes, and on `reveal`. Closing or reopening a folder drops only what is cached under it. A full-tree row is checked against the disk, with every folder above it, when the cursor leaves it and before it is rendered, reflowed, expanded, jumped to, or handed off (`e` / `O` / `R`). If it is gone, or a folder above it became a symlink so its path would leave the root, the listings that still show it are dropped. |
| `view_policy` | A pure decision: which view mode a file gets (deleted → diff; other changed files → configured diff or normal-file preference; markdown → rendered; else → syntax content) and the cycle order. |
| `preview` | Shared active/pinned preview values: an immutable applied document with captured origin identity and the width of its widest line, measured once, plus separate mutable interaction state (viewport, scroll, search, and paging) for each displayed preview. |
| `preview_layout` | Pure responsive geometry for the tree, active preview, and pinned preview. It keeps the preview divider distinct from the tree divider, applies the 20–80% pinned share from the right edge, and signals when a pin misses its 40-column floor so the no-pin tree/active geometry remains intact. |
| `focus_policy` | Pure focus cycle and action-target policy. With a visible pin it routes `Tab` through tree → active → pinned, skips an undrawn pin, gives pinned in-file navigation its own target, and rejects live-selection actions from the frozen reference. |
| `render` | Produce the content-pane text: classify the file, delegate styling to an external CLI, and **neutralize escape sequences** before display. |
| `presenter` | Draw the two-column (or zoomed / narrow) layout with ratatui, including persistent annotation markers and background-only styling; source-line backgrounds are applied beneath active line-select, ambient-selection, and search overlays, with a bounded one-cell cue for blank annotated lines. Draw active and pinned preview projections through the same rendering path, building only the source lines that show, surface the persistent hidden-pin widen notice on active, and report their independent viewport, scrollbar, and divider geometry back for hit-testing. The go-to-file and project-content-search popups share one finder-shaped layout while retaining mode-specific titles, placeholders, and status rows. |
| `picker` | The modal worktree-switcher overlay state (rows, cursor, horizontal scroll) drawn over the layout; captures its own nav / confirm / cancel keys while open. |
| `proc` | Shared subprocess reaping: `wait_until` (child wait through an absolute deadline) and `terminate_and_reap` (timeout-kill), used by the content renderer and the update gateway, so the timeout-kill semantics are defined once; and `capture`, which collects a git or herdr child's output, kills the child once the caller gives up on it, and does not wait for a process the child left behind. Also records the launch directory and pins renderer / editor / opener / herdr children to it (`in_launch_dir`). |
| `finder` | The modal go-to-file overlay and its cancellable background worker. Each opening builds a fresh index, coalesces queries, rejects stale completions, and shares immutable paths/rankings with the Presenter. A query edit waits a bounded 10 ms for its own result, so a small index paints results in the same frame as the keystroke. Cached sanitized widths and visible-row slices keep projection, layout, and draw independent of result count. Closing or re-rooting cancels work without joining on the UI thread. |
| `project_search` | Pure ephemeral project-content-search modal state: query, result rows, selection, horizontal scroll, captured ignored-file scope, and searching/limited status. No I/O. |
| `fuzzy` | A pure fuzzy matcher: rank file paths against a typed query (the finder's scoring), no I/O. |
| `index` | Build a deterministic flat list of root-relative file paths, honoring Git ignore/exclude rules unless explicitly asked to include ignored files and always excluding `.git/`; shared by the file finder and project-content scanner. |
| `repo_search` | Bounded project-content scanner (run only on its worker): walks with the file index's policy (`index::file_walk`, so the same repo-bounded `.gitignore` rules and `i` scope), literal smartcase matching (the `search::smartcase_needle` rule `/` uses), one result per source line, 1 MiB/file and 500-result caps, and defensive skipping of NUL-bearing, invalid-UTF-8, unreadable, or vanished files. Polls a cancellation probe between files and publishes cumulative partial hits at most every 50 ms. |
| `search` | Pure literal smartcase matching primitives shared by in-file and project-content search; in-file search returns every byte-offset match range in displayed document order, while the scanner asks for the first match on each source line. Never a regex; no I/O. |
| `highlight` | Overlay match highlighting onto the content pane: re-segment each line's spans at the match byte boundaries and patch a highlight style over the matched runs, with a distinct style on the current match. Pure; composes over the delegated render rather than re-rendering. |
| `text_layout` | Where display rows fall: ratatui's word wrapping reproduced grapheme for grapheme, and `RowMap`, the one answer to "which row does this line start on" and its inverse. The controller keeps a preview's wrapped layout until its content, width or line-select marks change; scroll limits, jumps, mouse mapping and drawing all read it. An overlay that marks part of a line never cuts a grapheme, so it leaves the rows as they were. Pure, no I/O. |
| `prompt` | The reusable Unicode-safe, cursor-aware single-line editor (initial text, insert/delete, backspace, Left/Right/Home/End) shared by finder/search appenders and the annotation editor. |
| `infile` | In-file-navigation modal state: which bottom prompt is open (go-to-line or in-file search), its `prompt` input buffer, the live `SearchState` (query, matches, current match), and the content-scroll snapshot for cancel-restore. |
| `lineselect` | Line-select modal state: anchor + marker source-line indices (plus mouse char carets), the focus-gated `L` entry that auto-switches to the source view, key/mouse handling, and the confirms — formatting the `path:line` / `path:start-end` reference (`Enter`), extracting selected text (`y`/`Y`), or snapshotting the covering line range for an annotation (`a`). All three name the displayed document's file, not the tree's selection. While a selection (or its annotation editor) is open, neither focus-gain nor a resize replaces the document; a render for a moved selection, or a reflow to a new width, happens as soon as it closes. Read-only. |
| `annotation` | Typed, session-only annotation domain state: monotonic IDs, normalized 1-based line ranges, immutable root-relative targets, normalized notes, deterministic store ordering, and the exact escaped `<file-annotations>` clipboard serializer (` -> ` separates reference from note, so a note containing a colon cannot reproduce the separator). Pure; no I/O. |
| `help` | Help overlay state: the embedded changelog source and About text, plus the section and vertical scroll position for the `?` overlay; also formats the display-only **Settings** section (`settings_text`) showing the config's effective values and load outcome, and the display-only **Keybindings** section (`keybindings_text`) listing every action's effective key(s) and description, marking customized bindings and surfacing any ignored `[keys]` entries (view-only, never an editor for the config file). Pure; no I/O: the changelog is compiled in at build time. |
| `input` | The keybinding registry (the single source of truth for each global action's intent name, default key(s), and description), the key-spec parser (a bindable-key whitelist, no `Ctrl`/`Alt`), the bindings resolver (layers a user's `[keys]` config over the registry into the effective key → intent map, precedence `config > default`, with an `Esc`-always-closes floor), and the pure key → intent dispatcher that decodes crossterm events against those effective bindings. |
| `intent` | The closed set of user intents (one exhaustive enum). |
| `controller` | Orchestrate intents → state changes; hold ephemeral session state, including the root-bound `AnnotationStore` and one frozen pinned preview; dispatch renders and project-content scans to their workers (a newer render stops the git diff of an unfinished one; a superseded render that is past its diff finishes and is dropped by sequence number), where a width-sensitive file is laid out for the pane with or without its scrollbar, whichever it will be drawn beside; map mouse events against fed-back geometry; and rebuild root-bound services on a worktree switch. A pin retains its captured origin and independent interaction state across re-root; it is removed only by unpin/replacement or session end. The controller's annotation projection root-joins file targets, follows the applied display rather than the live cursor, and exposes merged line ranges only when the applied render carries a source map. Feature submodules are `mod`, `mouse`, `help`, `finder`, `project_search`, `picker`, `infile`, `lineselect`, `annotation`, `pinned`, and `git_apply`. `git_apply` synchronizes the tree's baseline fallback markers even when `c` is off, so startup/refresh/baseline changes decorate the full tree; working-tree status takes precedence and `d` remains isolated. After launch, focus-gain, `r` and editor return ask git off the input thread, waiting for at most one query, with one more owed; an answer overtaken by a newer refresh is dropped unseen. `r`, a synchronous read and a re-root stop the running git, and so does a limit of 30 seconds; only a git that may be writing the index is left to finish. The branch name comes with the answer, so a pin asked for meanwhile waits for it; previews never ask git for it. One `Modal` enum type-enforces exclusive input ownership. Only a successful root change clears annotations; failure and same-root paths preserve them. Quitting or switching worktree with a non-empty store raises the `Modal::DiscardConfirm` layer (for a quit, outside search/unzoom) rather than silently discarding it; its `y` proceeds only on a successful clipboard write, and a switch re-validates its held target before committing. |
| `controller/project_search` | Project-content-search orchestration: open with the current `i` scope, route fixed raw modal keys, sequence and dispatch worker jobs, project results onto the shared finder popup, cancel stale work, and confirm through `open_target` so reveal, source-view selection, rendering, and line landing stay centralized. |
| `app` | The event loop (`run()`): assemble the live components, then `draw → poll input → route to the controller (or the active modal) → drain finished renders`, until the user closes the viewer. Keeps the process cwd on the current tree root (re-synced after a worktree switch) so herdr's `pane list` reports which root each viewer shows; external tools still start from the launch directory (`proc::in_launch_dir`), never the possibly untrusted root. Each tick also checks the backend size so a missed startup resize cannot strand stale layout; unchanged idle ticks do not redraw or rebuild `view_state`. The loop waits 50 ms for input, or 10 ms while a worker owes a result that the screen is waiting for (`Controller::awaiting_worker`). |
| `update` | Fixed official HTTPS sources, bounded display-only remote notices through a fail-silent Official Repository Gateway; a 15-second refresh uses optional system `curl` documents (1 MiB each), then atomically publishes a complete, safe-to-delete advisory cache. `update_check` is the sole config setting for both notice types, with `FILE_VIEWER_NO_UPDATE_CHECK` (legacy `HERDR_FILE_VIEWER_NO_UPDATE_CHECK`) as an environment fallback; `404` withdraws a spotlight. An independently published `spotlight-dismissal.json` remembers the last explicitly dismissed title/body, so refreshes cannot overwrite it; dismissal filters only the status row, never What's New or release notices. |
| `config` | Load & resolve the read-only TOML config: path resolution (`$HERDR_PLUGIN_CONFIG_DIR`, else XDG fallback), defensive parse (malformed input degrades to defaults, never panics), and precedence (config > env > default) → the `EffectiveSettings` consumed at startup by `controller`, `editor`, `render`, `opener`, and `update` (plus `open_direction`, which no TUI component reads: the launcher scripts probe it through the binary before the pane exists); it also parses the `[keys]` remapping table into `KeySpec` (string-or-array) entries the `input` bindings resolver layers over the registry. Never writes the file. |
| `editor` | Hand a file off to `$EDITOR`, or the config's `editor` override (launch only — never reads or writes the file). |
| `opener` | Read-only OS hand-off for the `O` / `R` keys: a pure per-OS argv builder (open-with-default-app / reveal-in-file-manager, overridable via the config's `open` / `reveal` keys) plus an `Opener` seam over the reused editor `Spawner`, spawned **non-blocking** (no terminal takeover, stdio nulled) so the TUI keeps running. |
| `launch` | The "launch-or-focus-or-toggle" decision behind the shell launch scripts (pure, hermetically testable). The tab variant is root-aware: it switches only to a viewer whose pane cwd resolves to the focused pane's root (the viewer keeps its process cwd on its tree root, `app::follow_root`), through an injected resolver. |
| `root_picker` | The `--pick-root` popup behind the `open-file-viewer-at` action (and Rex's floating picker): a `~/`-prefilled path prompt (the `prompt` editor) with directory and file `Tab` completion and cycling (a picked file roots at its directory and adds `FILE_VIEWER_OPEN`), `Esc`/`Ctrl-C` cancel, and `Enter` validation, then opens a split or tab/window via `herdr` or `rex` passing `FILE_VIEWER_ROOT=<dir>` (split in the configured `open_direction`; the launcher picks via `FILE_VIEWER_PICK_PLACEMENT`, with legacy `HERDR_FILE_VIEWER_*` fallbacks). Pure over an injected filesystem; lists directories, never writes. |
| `open_target` | Pure argv parse (`parse_args`), open-target parse/resolve (`path` / `path:line` from CLI `--open` or `FILE_VIEWER_OPEN` / legacy `HERDR_FILE_VIEWER_OPEN`, lexically normalized under the root), and helpers; the controller applies a target once at startup via reveal + optional pending go-to-line. |

## Data flow

```
herdr / Rex / CLI → env (HERDR_PLUGIN_CONTEXT_JSON, optional FILE_VIEWER_ROOT / FILE_VIEWER_OPEN)
          │
   host::from_env → root::resolve → git::default_baseline
          │
   Controller::new  ── wires live GitService / ContentProvider / EditorHandoff / Clipboard behind traits
          │
   optional open target (CLI --open > FILE_VIEWER_OPEN) → reveal + render [+ pending go-to-line]
          │
   event loop (app::run):  draw → poll input → handle(intent) → drain finished renders → repeat
```

**Rendering is off the input thread.** Selecting a file *dispatches* a render job to a worker
thread (`std::thread` + `mpsc`); `handle()` returns immediately so input never blocks on a slow
external renderer. The finished text arrives later and is drained by `Controller::poll()` each
tick. Jobs carry a monotonic sequence so a stale render for a file the user has left is dropped.
A renderer panic is contained (`catch_unwind`) so the worker survives. No `tokio`.

**Project-content scanning is off the input thread too.** Each nonempty `s`-popup query dispatches a
job containing the root, query, and ignored-file scope captured when the popup opened. One long-lived
`std::thread` worker collapses queued queries to the newest, runs the bounded `repo_search` scan, and
sends typed results back over `mpsc`, streaming partial hits while it runs. Every edit, open, close,
and re-root bumps a sequence the worker shares through an atomic, so a superseded scan stops at the
next file; `Controller::poll()` independently applies only the current sequence while the modal is
still open. The scanner is injectable (`Controller::set_project_searcher`) so tests can hold a scan
open and force a stale completion. A scanner panic
is contained, and confirming a result goes through the same `open_target` reveal/source-line path as
launch-time targets.

Annotation indicators are a Controller-owned, borrow-free `ViewState` projection, not fields on tree
nodes. File markers include collapsed targets. The displayed-file marker follows the applied content
path; numeric targets become line backgrounds only when that same applied render supplies
`RenderResult::source`. Rendered Markdown, diffs, placeholders, and in-flight selections therefore
retain file/title markers where applicable but never receive guessed source-line styling.

## Load-bearing decisions

- **Read-only.** The viewer never mutates a file or the git repository. Annotation add/edit/delete
  operations change only in-memory session state, and copy uses the same OSC 52 clipboard seam as
  path/line copy. The editor path is a hand-off to an external process. Every `git` invocation uses
  read-only subcommands.
- **Delegate rendering.** Markdown, diffs, and syntax highlighting are produced by best-in-class
  external CLIs (`glow`, `delta`, `bat`): the viewer builds only the shell and ingests their
  ANSI output. Each renderer is optional; a missing one degrades to plain text + a notice.
- **Git is first-class**, woven through the tree (status markers, colors, changed-only filter,
  baseline toggle) and the content pane (diff view), not a separate mode.
- **In-memory, ephemeral state only**, including annotations, which start empty and are scoped to
  the current root. A successful re-root clears them; failed and same-root attempts do not. The
  safe-to-delete advisory files (`update-check.json` and `spotlight-dismissal.json`) are the only
  persistent exceptions; neither changes the viewed root or git repo. `u` hides the complete
  advisory row for the current session and remembers the current spotlight's accepted title/body
  across launches. An unchanged spotlight stays hidden from the status row; a changed title/body
  can appear next session. Release notices remain session-only and What's New retains all details.
  Dismissal storage is injected into the controller; an unwired controller performs no disk I/O.

## Trust boundaries

Four untrusted inputs are handled defensively (see [SECURITY.md](SECURITY.md)):

1. **File content** is untrusted: preview content is fed to renderers on **stdin** (never as an
   argument), and renderer output is re-sanitized so no escape sequence can drive the terminal.
   Project search reads files directly only through strict bounds: at most 1 MiB, valid UTF-8, no NUL
   bytes, and at most 500 retained matching lines; unreadable or vanished files are skipped.
2. **The git repository** may be untrusted (an agent's worktree, a clone): every `git`
   invocation is hardened against repo-controlled code execution (no external diff/textconv,
   submodule diffs kept to the short gitlink summary, `--ignore-submodules=dirty` on `status` and
   `diff` so Git does not descend into populated submodule worktrees, neutralized
   `core.fsmonitor`/`core.hooksPath`, `GIT_NO_LAZY_FETCH=1` + empty `GIT_ALLOW_PROTOCOL` +
   `GIT_TERMINAL_PROMPT=0` blocking promisor lazy fetches and remote transports, and scrubbed
   repo-redirecting env including `GIT_CONFIG`). This hardening lives in
   **one** shared builder so it cannot drift between callers. Nor can the repo move the
   viewed root: `root` accepts git's top-level only when it is the directory whose `.git` entry
   resolves to the git dir git discovered, so a foreign `core.worktree` degrades to a plain browser
   at the launch directory.
3. **The herdr-injected context** is parsed defensively and degrades to a minimal default.
4. **Official remote-notice documents** come only from fixed HTTPS sources, stay bounded and
   fail-silent, and pass through terminal-control neutralization before display.

## Tests

`cargo test` runs unit tests, integration tests, and end-to-end tests that drive the real binary
over a pseudo-terminal (`expectrl`), plus ratatui `TestBackend` snapshot tests (`insta`). The e2e
tests stub the editor via `$EDITOR` and run in temp directories, so they need neither the
external renderers nor a live herdr.
