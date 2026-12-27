# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). Entries are short on purpose; follow the
`→` links for the full detail.

## [Unreleased]

### Added
- Standalone zero-Rust installers (`scripts/install.sh` for macOS/Linux and `scripts/install.ps1` for Windows PowerShell 5.1+) that download and SHA-256-verify published binaries with `FILE_VIEWER_VERSION` and `FILE_VIEWER_INSTALL_DIR` support, plus automated Homebrew formula generation (`file-viewer.rb` via `scripts/render-homebrew-formula.sh`) in the release workflow for `smarzban/homebrew-tap`. → [install](docs/install.md) · [Rex terminal](docs/rex.md)
- Native [Rex terminal](docs/rex.md) support via `file-viewer setup rex` (`alt+f` split, `alt+shift+f` root-aware window, `alt+d` / `alt+shift+d` floating directory picker), native `Z` block zoom, `W` worktree agent badges/pre-select, `--print-root`, host-environment isolation (so running outside herdr never talks to a background herdr server), and an embedded `markdown-style.json` fallback for standalone installs. → [Rex terminal](docs/rex.md)
- `double_click_file` configures what double-clicking a file in the tree does: `"activate"` (default zoom, same as `Enter`), `"open_with_app"` (same as `O`), or `"open_in_editor"` (same as `e`); folders always keep expand/collapse. Thanks @erkobg for the request (#232) → [configuration](docs/configuration.md) · [keys](docs/keys.md#mouse)

### Changed
- Renamed the crate, binary, release assets, Rex module (`file-viewer.lua`), standalone config/cache dirs (`~/.config/file-viewer`, `~/.cache/file-viewer`), and environment variables (`FILE_VIEWER_*`) from `herdr-file-viewer` to `file-viewer` (`smarzban/file-viewer`). Existing herdr installs need zero migration (the herdr plugin id remains `herdr-file-viewer`), `FILE_VIEWER_*` falls back to `HERDR_FILE_VIEWER_*`, standalone config falls back to `~/.config/herdr-file-viewer/config.toml`, and `file-viewer setup rex` automatically migrates an older `herdr-file-viewer.lua` setup in place while keeping custom shortcuts. → [install](docs/install.md) · [Rex terminal](docs/rex.md)
- Scrolling a file no longer slows down with the number of its lines, wrapped or not. → [usage](docs/usage.md#viewing-a-file)
- The `f` finder now ranks matches with fzf-style scoring: consecutive letters and word starts rank higher (e.g. `set` puts `settings.rs` above `sweet.rs`), file-name matches still outrank directory-only matches, shorter paths break ties, and case folding covers non-ASCII letters. Thanks @shakhin85 (#233) → [usage](docs/usage.md#finding-a-file-fast)
- The viewer opens, refreshes and shows diffs faster: it starts fewer git processes and no longer pauses after each one. → [usage](docs/usage.md#git-awareness)
- Returning to the pane, `r` and leaving the editor no longer freeze the viewer while git runs; change markers follow when it answers, and `r` replaces a git that hangs. → [usage](docs/usage.md#git-awareness)
- In the `d` view, moving off a folder with many new files shows the next file at once instead of waiting for the whole folder diff. → [usage](docs/usage.md#git-awareness)
- Markdown files and diffs appear at the width that suits them. A long one used to render up to three times while you watched, because the scrollbar disappearing behind `Rendering…` counted as a resize. In the `d` view a folder's diff now follows the pane when you resize it. → [usage](docs/usage.md#viewing-a-file)

### Fixed
- Untrusted partial clones can no longer trigger lazy fetches or remote transport helpers (`uploadpack`, `ssh`, `ext::`) while browsing, and an inherited `GIT_CONFIG` can no longer hide repository filters from the filter inventory. → [security](SECURITY.md)
- Control characters hidden inside a malformed colour sequence are dropped from file content, and names in the open-at-directory prompt are cleaned like every other name. Neither reached the terminal before. → [security](SECURITY.md)
- Wheel bursts coalesce intermediate redraws while input is queued, and scroll steps at a preview or tree edge skip redundant redraws and rescans, so rapid scrolling stays responsive. Thanks @gavraz (#222) → [usage](docs/usage.md#using-the-mouse)
- `/` no longer freezes the viewer on a minified file with thousands of matches on one line. → [usage](docs/usage.md#navigating-within-a-file)
- On Windows, `O` and `R` pass native backslash paths and quote the path for Explorer (`/select,"<path>"`), so files in folders with spaces, commas, or `=` open and reveal instead of falling back to Documents. Thanks @oakbal (#227) → [usage](docs/usage.md#handing-a-file-off)
- A crash in a background render or search no longer leaves the terminal unusable while the viewer is still running, and a crashed project search says so instead of `No matches`.
- Moving through the tree no longer lags in a directory with thousands of files: the tree reads each open folder once and remembers it. A file created or deleted elsewhere now shows at the next refresh (`r`, regaining focus, returning from the editor, or `b`) or when its folder is reopened, not on the next keypress. Thanks @shakhin85 (#234) → [usage](docs/usage.md#the-tree)
- The `c` and `d` views stay responsive with thousands of changed files spread over many folders. → [usage](docs/usage.md#git-awareness)
- Deleting a file elsewhere while selecting its lines with `L`, or annotating them, no longer attributes the copied reference or the note to another file. → [usage](docs/usage.md#git-awareness)
- A note started with `a` right after `L` is no longer lost when the source view finishes loading. Any popup opened in that moment now stays open. → [usage](docs/usage.md#annotating-files-and-ranges)
- In the `c` and `d` views, `e`, `O` and `R` no longer open a file outside the tree when its folder was replaced by a symlink. → [usage](docs/usage.md#the-tree)
- A file's content appears sooner after you select it, and holding `j` shows the files that load fast enough instead of only `Rendering…`. → [usage](docs/usage.md#viewing-a-file)
- A repository can no longer run a program through a submodule `diff.external` (or, on older git, a submodule textconv) while a diff is shown. Nested submodule diffs stay a one-line gitlink summary. → [security](SECURITY.md)
- The tab launcher answers faster when the workspace has no viewer yet: it no longer asks git which repository you are in. → [summoning](docs/summoning.md)
- A filter configured only inside a populated submodule no longer runs when the viewer reads status or a diff. Submodule worktrees are skipped during status and diff; changed submodule commits are still shown, and opening a submodule as the root inspects its files as usual. → [security](SECURITY.md) · [usage](docs/usage.md#git-awareness)
- A file or folder whose name contains `[`, `*` or `?`, or starts with `:`, now shows its own diff. An untracked `app/[id]/page.tsx` could show the diff of `app/i/page.tsx`. → [usage](docs/usage.md#git-awareness)
- The `?` Keybindings list and the remappable-actions table now describe `L` as tree-scroll or line-select, and `Tab` as cycling tree, active preview, and pinned preview. → [keys](docs/keys.md) · [configuration](docs/configuration.md#keybindings)
- With wrapping on, `:`, `/`, the scroll end and mouse selection now land on the right row in files with Chinese, Japanese or Korean text, emoji or combined characters, and on indented lines in `L`. → [usage](docs/usage.md#navigating-within-a-file)
- An emoji made of several characters, such as one with a skin tone, is marked and copied as one: a search match or a selection no longer cuts it in two, and the mouse picks the character under the pointer after it. → [usage](docs/usage.md#using-the-mouse)
- The scrollbar of a wrapped file has the right size as soon as it appears, instead of after the next key press. → [usage](docs/usage.md#viewing-a-file)
- A markdown file that needs a scrollbar at the full width but not at the narrower one no longer renders over and over at that exact pane height.
- Reading a repository's filter configuration no longer waits forever when an included file does not return. The read gives up after a short budget and git features are unavailable in that repository, rather than running git with an unknown filter set.
- A herdr that stops answering no longer freezes the viewer: `W` and `Z` wait at most 5 seconds for each answer they need from it. → [usage](docs/usage.md#switching-worktree)
- A repository `core.worktree` that points at another directory no longer becomes the viewed tree. The viewer stays on the directory that was opened. → [usage](docs/usage.md#the-tree)
- After a worktree switch, git status arriving late no longer resets the scroll and search of a file it does not change, replaces a file while its lines are being selected, or drops a queued `:` jump. Pressing `b` during the switch no longer empties the `d` view. → [usage](docs/usage.md#switching-worktree)

## [1.18.0] - 2026-10-08

### Added
- `s` searches file contents across the project and opens the match at its line. Thanks @neverendingstory (#174) → [usage](docs/usage.md#searching-file-contents) · [keys](docs/keys.md)
- `x` closes every open folder in the tree at once (tree focus only; remappable as `close_all`). Thanks @sftinc (#198) → [keys](docs/keys.md)
- `open-file-viewer-at` and `open-file-viewer-at-tab` open the viewer at a directory you pick from a prompt; agents can pass `--env HERDR_FILE_VIEWER_ROOT=<dir>`. → [summoning](docs/summoning.md#open-at-another-directory)
- `expand_changed` opens the tree's folders to files with uncommitted changes. Off by default. Thanks @sftinc (#188) → [configuration](docs/configuration.md) · [usage](docs/usage.md#git-awareness)
- `changed_only` starts the viewer on the changed-only tree, as if `c` had been pressed. Off by default. Thanks @TheHolyWaffle for the request (#195) → [configuration](docs/configuration.md) · [usage](docs/usage.md#git-awareness)

### Fixed
- Go-to-file (`f`) no longer freezes on very large roots such as `$HOME`. Thanks @sanjaibalajee (#177) and @lemonbalms for the report (#173) → [usage](docs/usage.md#finding-a-file-fast)
- The open file reloads when you focus the viewer after it was edited, committed or staged elsewhere, keeping your scroll and search. Thanks @sftinc for the request (#180) → [usage](docs/usage.md#git-awareness)
- The selected file stays selected when files appear or disappear above it. Thanks @sftinc (#181)
- The tree shows committed branch changes (`M`/`A` markers and folder dots) from startup, without toggling `c`. Thanks @rsaulo (#186, #187) → [usage](docs/usage.md#git-awareness)
- The first frame no longer stays clipped when a startup resize is missed. Thanks @rsaulo (#184, #185) → [usage](docs/usage.md#the-tree)
- Mouse selection now follows terminal cell width across full-width CJK text, including wrapped and scrolled lines. Thanks @nonhana for the report (#143) → [usage](docs/usage.md#using-the-mouse)
- Markdown code comments and subheadings are easier to read (WCAG AA contrast). Thanks @neverendingstory (#176) → [renderers](docs/renderers.md#bundled-markdown-palette)
- A dismissed project spotlight (`u`) stays dismissed across launches until its text changes. Thanks @rsaulo (#182, #183) → [usage](docs/usage.md#staying-up-to-date)

### Changed
- The binary-file placeholder now points at `O` to open the file in the default app. Thanks @sftinc (#190) → [usage](docs/usage.md#handing-a-file-off)
- The tab action (`prefix+shift+f`) only switches to a viewer showing your current repo; a running viewer keeps its working directory on the root it shows. → [summoning](docs/summoning.md#open-in-a-tab-instead-of-a-split)
- The docs read more plainly throughout. Thanks @will-isles (#175)
- Requires herdr 0.7.5 or newer. → [install](docs/install.md)

## [1.17.0] - 2026-09-16

### Added
- `open_direction`: choose which way the summon key splits your pane — `"right"` (the default, viewer beside your work) or `"down"`, which keeps the terminal on top and puts the viewer underneath. `"bottom"` is accepted as a synonym. The tab action is unaffected, and the launcher reads it per summon, so the next `prefix+f` obeys it with no reload. Thanks @diegopzz and @pmaxvsbobo (#152, #167) → [configuration](docs/configuration.md) · [summoning](docs/summoning.md#split-beside-or-below)

### Fixed
- Restore Git status, branch, and diffs on git 2.39 (Apple’s Xcode git), while disabling configured filter commands. Thanks @arykhoda (#160, #162) → [usage](docs/usage.md#git-awareness) · [install](docs/install.md)
- The tree and Go-to-file index no longer inherit `.gitignore` rules from an unrelated directory or repository above a browsed Git repository. The ancestor-`.gitignore` search climbed to the filesystem root with no repo-boundary check, so a repo nested under an unrelated enclosing `.gitignore` (a monorepo checkout, a dotfiles-managed home directory) could render a completely empty tree with no error. Thanks @rubenvarela (#166).
- Content placeholders now distinguish a binary file from a broken symlink, an out-of-root path, an unreadable file, or a non-regular file. Thanks @samsimsom (#171)

### Changed
- `baseline = "base"` or `"head"` selects the Git diff baseline used when the viewer starts. Omitting it keeps the existing context-smart default, and `b` still toggles during the session. Thanks @AntonyKor (#138) → [configuration](docs/configuration.md)
- `←`/`h` now walks up from a file or already-collapsed directory in the normal tree, collapsing the nearest visible parent and updating the content pane. Changed-only and status trees keep their existing behavior. → [usage](docs/usage.md#the-tree) · [keys](docs/keys.md)

## [1.16.0] - 2026-08-15

### Added
- Pinned preview: press `p` on a settled file to freeze it on the right while you keep browsing on the left. `p` again unpins it, or press `p` on another file to replace it. `Tab` moves between the tree, the active file, and the pin. Hold a file from one worktree and switch (`W`) to compare it with another. → [usage](docs/usage.md#pinned-previews) · [keys](docs/keys.md)
- `changed_file_view`: choose whether existing Git-changed files initially open as diffs (default) or in their normal rendered Markdown/syntax-content view; deleted paths stay diff-first, and `v` still cycles through the diff views. Thanks @umutciloglu (#146) → [configuration](docs/configuration.md) · [usage](docs/usage.md#viewing-a-file)

### Fixed
- Agent skill: the launch instructions no longer tell agents to pass `--cwd`. herdr resolves the manifest's relative pane command against it, so the launch failed with `plugin_pane_open_failed` — or worse, inside a built plugin checkout, silently ran that checkout's binary. The skill and the `docs/usage.md` snippet now explain that the viewed root follows the *focused herdr pane's* directory, so an agent's own `cd` does not move it. Thanks @AntonyKor (#139) → [agent skill](skills/file-viewer/SKILL.md) · [usage](docs/usage.md#teach-your-agent)

## [1.15.0] - 2026-08-03

### Added
- Bundled `herdr-file-viewer` agent skill: agents can resolve a file, source location, or function definition and open it in a fresh Files pane. Includes safe target handling, an explicit user-confirmation prompt for proactive offers, and platform guidance. → [agent skill](skills/file-viewer/SKILL.md) · [usage](docs/usage.md#teach-your-agent)
- `show_ignored`: show gitignored (and git-excluded) files at startup, exactly as if the `i` key had already been pressed once. `.git/` stays hidden regardless, and the `i` key still toggles the state during the session. Off by default. Thanks @leonfox28 for the suggestion (#119) → [configuration](docs/configuration.md)
- `compact_dirs`: draw a chain of single-child directories as one row (`src/main/java/br/com` instead of six indented rows), in both the full tree and the changed-only view. Off by default; worth turning on when your paths are deeper than your pane is wide. Thanks @Jprnp (#132) → [configuration](docs/configuration.md) · [usage](docs/usage.md#the-tree)
- `]` / `[` jump the tree cursor to the next / previous changed file, wrapping at the ends with a notice — `n`/`N` for the tree instead of arrowing past directory rows. Walks the set the tree is filtered by (working-tree status under `d`, else the baseline-aware set behind `c` / `b`) and expands a collapsed directory to reach a changed file inside it. Thanks @Jprnp (#131) → [usage](docs/usage.md#git-awareness) · [keys](docs/keys.md)
- Page-wise scrolling: `Space` / `PageDown` move down one screenful and `PageUp` moves up one, paging the content pane when it is focused and the tree cursor otherwise. The step is the focused pane's live height, so it follows a resize and stays a screenful in the narrow single-column layout. `Space` follows the pager convention (`less`, `more`, `man`, and so `bat`); both are remappable as `page_down` / `page_up`. Thanks @wasuregusa18 (#133) → [keys](docs/keys.md) · [configuration](docs/configuration.md#keybindings)

### Changed
- The `[keys]` configuration snippet in the docs is clearer. Thanks @petrusck (#120) → [configuration](docs/configuration.md#keybindings)

### Fixed
- Windows: `config.toml` is read again. The Windows launchers spawn the viewer by absolute path (they cannot use the manifest's relative pane command), so the pane never received `HERDR_PLUGIN_CONFIG_DIR`; the viewer then fell back to `$XDG_CONFIG_HOME` / `$HOME`, which Windows does not set, resolved a relative path, and correctly refused to read it. Every key — `editor`, `tree_width`, `tree_max_cols`, the lot — was silently ignored. The launchers now pass the directory through, and a standalone run falls back to `%USERPROFILE%\.config\herdr-file-viewer\config.toml`. Thanks @Jprnp (#129) → [configuration](docs/configuration.md#file-location)
- Tree rows now indent by depth alone. A file row reserved no space for the expand arrow, so a file sat two columns left of a directory at the same depth — putting every file in the exact column of its parent directory's name, and every top-level file two columns left of the directory beside it. Files now reserve the arrow's width, so siblings line up and a child always reads one level in from its parent. Thanks @Jprnp (#130) → [usage](docs/usage.md#the-tree)
- **Windows only:** AltGr characters now trigger their bound actions; only `Ctrl+Alt` plus optional `Shift` on character keys is inferred as AltGr. Thanks @Jprnp (#128) → [keys](docs/keys.md)

## [1.14.0] - 2026-07-20

### Added
- Launch open target: open straight to a file (and optional line) via `--open <path>[:line]` or `HERDR_FILE_VIEWER_OPEN` (flag wins). Same `path:line` shape as a copied line reference. Teach your agent the flag and you can just ask it to open a file, jump to a line, or show a function in the viewer. Thanks @tieubao for the suggestion (#109). → [usage](docs/usage.md#open-at-a-known-file) · [teach your agent](docs/usage.md#teach-your-agent)
- Double-click the content pane title (filename border) to toggle zoom / show or hide the tree (same as `z`). Complements double-clicking a file in the tree to open zoomed. Thanks @nullbio for the suggestion (#106). → [keys](docs/keys.md#mouse)
- `D` cycles changed-file diffs through Delta unified, Delta side-by-side, and plain git diff presentation. Thanks @rrrrnmtsu (#111). → [usage](docs/usage.md#git-awareness) · [keys](docs/keys.md)
- Git-status mode (`d`): filter the tree to current working-tree status and force working-tree diffs (file or directory-scoped); sticky until `d` again, mutually exclusive with baseline-aware `c`. Thanks @jellydn (#110). → [usage](docs/usage.md#git-awareness) · [keys](docs/keys.md)

### Fixed
- Diff and full-file-diff panes now pass the pane width to Delta, so side-by-side diffs size their columns to the pane instead of a fixed fallback, and re-render on resize. Thanks @rrrrnmtsu (#111).

## [1.13.0] - 2026-07-16

### Added
- Configurable content-preview caps: `preview_max_lines` (100–100000, default 10000) and `preview_max_kib` (64–65536 KiB, default 1024 = 1 MB) set how much of a file the content pane shows before a truncated preview. → [configuration](docs/configuration.md)
- Session-only file and line/range annotations, with persistent tree/title/source-line indicators, stable dialogs, an overview for edit/delete/clear-all, and exact clipboard export. Quitting or switching worktree with annotations held confirms first, listing what would be lost (`y` copies them and continues, `Esc` cancels); disable with `confirm_discard = false`. Thanks @mschwarzmueller (#100, #101). → [usage](docs/usage.md#annotating-files-and-ranges)

### Changed
- Settings tab shows each setting's effective value instead of a `(default)` placeholder; the renderer commands are no longer listed (they live in the config file). → [configuration](docs/configuration.md)

### Fixed
- Native Windows launchers now preserve non-ASCII pane titles and paths while parsing herdr JSON, instead of falling back to the plugin install directory. Thanks @mkioutcc (#105).

## [1.12.0] - 2026-07-13

### Added
- Configurable tree layout: `tree_width` (split %, 20–80), `tree_position` (`left`/`right`), and `tree_max_cols` (column cap). → [configuration](docs/configuration.md)
- Configurable mouse-wheel scroll speed: `scroll_lines` (1–10). Thanks @alargoa (#93). → [configuration](docs/configuration.md)
- Customizable keybindings: remap any global key with a `[keys]` table; the `?` overlay lists effective keys. → [keybindings](docs/configuration.md#keybindings)
- Config file (`config.toml`): override the editor, renderer/opener commands, and startup toggles (read-only, `config > env > default`). → [configuration](docs/configuration.md)
- `Z` full-screens the selected file (in-pane zoom + the herdr pane zoom); `z` still zooms in-pane only. → [keys](docs/keys.md)

### Changed
- Default tree width is now 30% (was 40%), for more content room.
- Tree is capped at 30 columns by default so it stays compact on wide panes.
- Docs reorganized: the README is a lean front door; the full reference moved to [docs/](docs/README.md), plus a `CONTRIBUTING.md` and issue/PR templates.

### Fixed
- Wide markdown tables now fit the pane instead of shattering; `w` toggles a full-width scrollable view.

## [1.11.0] - 2026-07-09

### Added
- Ambient mouse text selection: click-drag in the content pane to select text and copy on release; `Shift`+drag keeps the terminal's native selection. Thanks @j-pollack (#78). → [keys](docs/keys.md#mouse)
- `y`/`Y` in line-select mode copy the selected content (no line-number gutter, indentation preserved); `Enter` still copies the `path:line` reference.

### Changed
- In line-select mode a mouse press now places the caret; copying is always an explicit `Enter`/`y`.

### Fixed
- Open-in-tab (`prefix+shift+f`) no longer jumps to a viewer in another workspace.
- Closed the left gap in the rendered-markdown and diff views (now aligned with the syntax view).

## [1.10.0] - 2026-07-07

### Added
- Reveal in file manager (`R`) and open with the OS default app (`O`): read-only, non-blocking hand-offs. Thanks @amitav13 (#68). → [keys](docs/keys.md)

## [1.9.0] - 2026-07-06

### Added
- Copy a line reference: `L` line-select mode. `Enter` copies `path:line` (or `path:start-end`) over OSC 52; `j`/`k` move the marker, `Shift` extends. → [keys](docs/keys.md)

## [1.8.0] - 2026-07-05

### Added
- Native Windows support (preview): builds and runs on `x86_64-pc-windows-msvc`; summon via the `-windows` action ids. Thanks @sanirudh17 (#58). → [Windows](docs/windows.md)

## [1.7.0] - 2026-06-30

The "Optimisations" release: accessibility cues, UX papercuts, and internal hardening.

### Added
- Tree horizontal scroll is keyboard-reachable: `H`/`L` scroll the tree left/right (inert unless the tree is focused).
- A `? help` hint on the content pane's bottom border, so the help overlay is discoverable.
- Empty-state guidance: `Directory: select a file to view` and `No files` instead of a blank pane.

### Changed
- Non-color accessibility cues alongside color: a `●` on dirty directories, a `▶` on the active help tab, a `(current)` label on the current worktree, and theme-relative `REVERSED` highlights for the current match and status banners.
- Renderer fallback notices are now short and actionable instead of raw OS errors.
- Editor hand-off distinguishes a launch failure from a non-zero editor exit.
- Internal: shared the subprocess reaper, hardened test timing/coverage, and fixed doc drift across `install.md` / `renderers.md` / `ARCHITECTURE.md` and the release workflow.

### Fixed
- Content pane no longer shows a stale file under a new title while a render is in flight (shows a `Rendering…` placeholder).

## [1.6.0] - 2026-06-28

### Added
- Go to line (`:`): jump the content pane to a source line by number. → [usage](docs/usage.md)
- Search in file (`/`, `n`/`N`): smartcase, works in every view. → [usage](docs/usage.md)
- Go to file (`f`): fuzzy-find any file in the tree. → [usage](docs/usage.md)
- Help overlay (`?`): What's New + About.
- The tree names its root (top border) and branch (bottom border).

### Changed
- Install reuses the latest released binary even when `main` is ahead of the tag (matches by version, not commit). → [install](docs/install.md)

### Fixed
- The worktree picker's `←` responds immediately after over-scrolling right.

## [1.5.0] - 2026-06-25

### Added
- Scrollbars on the tree and content panes (draggable; press the track to jump).
- The tree scrolls horizontally (horizontal wheel or scrollbar drag) to read long names.
- Hide hidden files (`.`): drop dot-prefixed entries, independent of the gitignore toggle. Thanks @julianduque (#46).

### Fixed
- The tree scrolls to follow the selection on long file lists. Thanks @julianduque (#45).

## [1.4.0] - 2026-06-25

### Added
- Switch worktree (`W`): re-root the viewer at another git worktree in place (read-only, no checkout). The picker marks the current worktree, pre-selects the one with an active herdr agent, and shows each branch + agent status. Thanks @mitralone (#40). → [usage](docs/usage.md)

### Changed
- All notice-strip messages are now stripped of control characters at the render sink.

## [1.3.0] - 2026-06-24

### Added
- Copy a file's path: `y` (repo-relative) / `Y` (absolute), over OSC 52. Thanks @riclib (#37, #38). → [keys](docs/keys.md)

### Security
- The copied path and its notice are stripped of control characters, so a maliciously-named file can't paste-inject or emit a terminal escape.

## [1.2.2] - 2026-06-23

### Changed
- Docs-only re-tag (binary unchanged from 1.2.1): slimmed the README and moved the longer guides into `docs/`, documented `$EDITOR` setup for `e`, added a rendered-markdown screenshot, and trimmed `SECURITY.md`.

## [1.2.1] - 2026-06-23

### Fixed
- Prebuilt install path now works for a normal `herdr plugin install`: the gate compares `HEAD` to a published `COMMIT` marker instead of a local tag (which the install checkout lacks).

## [1.2.0] - 2026-06-23

### Added
- Prebuilt-binary install: tagged releases ship SHA-256-verified binaries for macOS (arm64 + x86_64) and Linux x86_64, so no Rust toolchain is needed on supported platforms (source build on any miss). → [install](docs/install.md)

## [1.1.0] - 2026-06-22

### Added
- Update-available notification: a once-a-day check (read-only `git ls-remote`, off the UI thread) shows a dismissable banner when you're behind; `u` dismisses it, `HERDR_FILE_VIEWER_NO_UPDATE_CHECK` opts out. → [install](docs/install.md)

### Changed
- Clarified updating: re-running `herdr plugin install …` pulls the latest; `--ref` only pins a version.

## [1.0.0] - 2026-06-22

First public release: a git-aware, read-only file viewer that runs as a herdr plugin pane.

### Added
- Tree scoped to your work: rooted at the git worktree top-level (else the launch dir), `.gitignore`-aware with a reveal toggle.
- Git woven in: per-file `M`/`A`/`D`/`?` status markers, a changed-files-only filter, and a baseline toggle (merge-base ⇄ `HEAD`).
- The right view per file: diff for a changed file, rendered markdown, else syntax-highlighted content; cycle with `v` (incl. a full-file diff).
- Navigable content: scroll all directions, wrap (`w`), resize the split (`<`/`>`), zoom (`z`).
- Open in `$EDITOR` (`e`): a read-only hand-off.
- Two ways to summon it: a split action and an idempotent tab action. → [summoning](docs/summoning.md)
- Delegated rendering to `glow` / `delta` / `bat`, each optional with a plain-text fallback. → [renderers](docs/renderers.md)
- Refresh (`r`) and automatic git re-read on focus-gain.

### Security
- Read-only by construction; untrusted content is escape-neutralized and fed to renderers on stdin; every `git` invocation is hardened for untrusted repos. See [SECURITY.md](SECURITY.md).

[1.12.0]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.12.0
[1.11.0]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.11.0
[1.10.0]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.10.0
[1.9.0]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.9.0
[1.8.0]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.8.0
[1.7.0]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.7.0
[1.6.0]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.6.0
[1.5.0]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.5.0
[1.4.0]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.4.0
[1.3.0]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.3.0
[1.2.2]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.2.2
[1.2.1]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.2.1
[1.2.0]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.2.0
[1.1.0]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.1.0
[1.0.0]: https://github.com/smarzban/herdr-file-viewer/releases/tag/v1.0.0
