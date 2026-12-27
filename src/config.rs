//! Load and resolve the plugin's read-only TOML config into [`Config`] and [`EffectiveSettings`].
//!
//! Parsing is defensive: malformed or wrong-typed TOML degrades to `Config::default()` (AC-14),
//! and unknown keys are ignored (AC-16, AC-17).

use serde::Deserialize;

/// The built-in **scroll step**: how many lines (or finder list items, or help-overlay lines) the
/// mouse wheel advances per wheel event when the config supplies no valid `scroll_lines`. This is
/// the single source of truth for both the resolver's default and the controller's initial value.
pub const DEFAULT_SCROLL_LINES: u16 = 3;

/// The largest accepted `scroll_lines`. Past ~this many lines per event the wheel just jumps to the
/// pane edge (the content/finder/help views clamp to their bounds), so a larger configured value is
/// clamped down to this rather than taken literally — keeping the setting to sane line-scrolling
/// instead of page-jumping. The effective range is therefore `1..=MAX_SCROLL_LINES`.
pub const MAX_SCROLL_LINES: u16 = 10;

/// The built-in **tree width**: the directory tree column's share of the viewer pane (percent) at
/// startup, when the config supplies no valid `tree_width`. Also the controller's initial
/// `split_pct`.
pub const DEFAULT_TREE_WIDTH: u16 = 30;
/// The narrowest accepted **tree width**, in percent — the same floor the live keyboard/drag resize
/// enforces, so the tree column can never collapse. A configured value below this clamps up to it.
pub const MIN_TREE_WIDTH: u16 = 20;
/// The widest accepted **tree width**, in percent — the same ceiling the live resize enforces, so
/// the content column can never collapse. A configured value above this clamps down to it. The
/// effective range is therefore `MIN_TREE_WIDTH..=MAX_TREE_WIDTH`.
pub const MAX_TREE_WIDTH: u16 = 80;

/// The built-in **tree column cap**: the maximum width, in character columns, the directory tree may
/// occupy regardless of [`DEFAULT_TREE_WIDTH`]. On a wide pane (a full tab, a big monitor)
/// `tree_width` percent would over-allocate — a 50+-column tree that is mostly blank space after the
/// filenames — so the tree is `min(tree_width% of the pane, tree_max_cols)`. Owner-set to 30: a
/// compact tree that fits typical filenames, so the extra width of a wide pane goes to the content
/// pane. Bites once the pane is wider than ~`tree_max_cols * 100 / tree_width%` columns (~100 at the
/// defaults); below that the percentage governs. A hand resize (drag / grow key) lifts the cap.
pub const DEFAULT_TREE_MAX_COLS: u16 = 30;
/// The narrowest accepted **tree column cap**: a configured value below this clamps up to it, so the
/// tree can never be capped to an unreadable sliver.
pub const MIN_TREE_MAX_COLS: u16 = 10;
/// The widest accepted **tree column cap**. A value this large never bites on any real terminal, so
/// it is the escape hatch for "no cap"; larger values clamp down to it. The effective range is
/// `MIN_TREE_MAX_COLS..=MAX_TREE_MAX_COLS`.
pub const MAX_TREE_MAX_COLS: u16 = 1000;

/// The built-in **content preview line cap**: past this many lines a file (or a large diff) is shown
/// as a truncated preview plus a visible notice (AC-13), not whole. `preview_max_lines` overrides it.
/// Mirrors [`crate::render::Caps::default`]'s line cap so a config-absent run is unchanged; the
/// `render_caps_default_matches_config_defaults` test pins the two together.
pub const DEFAULT_PREVIEW_MAX_LINES: u32 = 10000;
/// The fewest lines a preview cap may be set to — below this the pane could truncate away almost
/// everything, so a smaller configured value clamps up to it.
pub const MIN_PREVIEW_MAX_LINES: u32 = 100;
/// The most lines a preview may show. Bounds the work the render pipeline (external CLI +
/// `ansi-to-tui` parse) does per file so a huge cap cannot wedge the UI; a larger value clamps down.
pub const MAX_PREVIEW_MAX_LINES: u32 = 100_000;

/// The built-in **content preview size cap**, in KiB: past this many kibibytes a file is previewed,
/// not shown whole, and it bounds the actual disk read so a giant/hostile file is never slurped
/// (AC-N1). `preview_max_kib` overrides it. 1024 KiB = 1 MiB. Mirrors [`crate::render::Caps::default`].
pub const DEFAULT_PREVIEW_MAX_KIB: u32 = 1024;
/// The smallest preview size cap (KiB); a smaller configured value clamps up to it.
pub const MIN_PREVIEW_MAX_KIB: u32 = 64;
/// The largest preview size cap (KiB) — 64 MiB. Even the maximum is a finite read, so the
/// bounded-read guarantee (AC-N1) holds at every setting; a larger value clamps down to it.
pub const MAX_PREVIEW_MAX_KIB: u32 = 65_536;

/// Which side of the content pane the directory tree is drawn on (`tree_position` config key). A
/// pure display preference; the config value is a lenient `Option<String>` resolved into this by
/// [`resolve`] (case-insensitive, trimmed), so this enum is never deserialized directly. `Left` is
/// the default (today's layout).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TreePosition {
    /// Tree on the left of the content pane (the default, today's layout).
    #[default]
    Left,
    /// Tree on the right of the content pane.
    Right,
}

impl TreePosition {
    /// The lowercase label shown in the read-only Settings overlay (`left` / `right`).
    pub fn label(self) -> &'static str {
        match self {
            TreePosition::Left => "left",
            TreePosition::Right => "right",
        }
    }
}

/// Where the summon action splits the pane you invoke it from (`open_direction` config key):
/// `Right` puts the viewer beside your work (the default, today's layout), `Down` puts it
/// underneath so the terminal keeps the top half.
///
/// Unlike [`TreePosition`], this governs the HOST split, not the layout inside the viewer's own
/// pane — so it is consumed by the launcher scripts (`--open-direction`), not by the presenter.
/// The config value is a lenient `Option<String>` resolved into this by [`resolve`], so this enum
/// is never deserialized directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenDirection {
    /// Split to the right of the invoking pane (the default, today's layout).
    #[default]
    Right,
    /// Split below the invoking pane — terminal on top, viewer underneath.
    Down,
}

impl OpenDirection {
    /// The lowercase label shown in the read-only Settings overlay — and, not by coincidence, the
    /// exact token herdr's `--direction` flag accepts, so the launcher passes it through verbatim.
    /// Keep the two meanings together: a label that drifts from herdr's vocabulary silently
    /// degrades the launcher back to its `right` fallback.
    pub fn label(self) -> &'static str {
        match self {
            OpenDirection::Right => "right",
            OpenDirection::Down => "down",
        }
    }
}

/// What double-clicking a **file** row in the tree does (`double_click_file` config key).
/// Directories always keep expand/collapse. A lenient `Option<String>` in [`Config`] resolved into
/// this by [`resolve`] (trimmed, case-insensitive), so this enum is never deserialized directly.
/// `Activate` is the default (today's zoom behavior).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DoubleClickFile {
    /// Open the file in zoom mode, matching `Enter` (the default).
    #[default]
    Activate,
    /// Hand the file off to the OS default application, matching `O`.
    OpenWithApp,
    /// Hand the file off to the external editor, matching `e`.
    OpenInEditor,
}

impl DoubleClickFile {
    /// The lowercase label shown in the read-only Settings overlay (`activate` / `open_with_app` /
    /// `open_in_editor`).
    pub fn label(self) -> &'static str {
        match self {
            DoubleClickFile::Activate => "activate",
            DoubleClickFile::OpenWithApp => "open_with_app",
            DoubleClickFile::OpenInEditor => "open_in_editor",
        }
    }
}

/// A `[keys]` entry's value: the key(s) an intent binds to, written **either** as a single string
/// (`refresh = "g"`) **or** as a TOML array of strings (`nav_up = ["w", "Up"]`). `#[serde(untagged)]`
/// tries the variants in order, so `One(String)` must come first: a bare string deserializes to
/// `One` and an array to `Many` (order verified by `specs/keybinding-registry/probe-keyspec-untagged.txt`).
/// Semantic validation (bindable-key check, replace-semantics, clashes) happens later in the
/// Bindings Resolver; this type is deserialization-shape only.
#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum KeySpec {
    One(String),
    Many(Vec<String>),
}

/// The shape of the plugin's TOML config file. Every field is optional so a partial config
/// loads only the fields it recognizes; unknown keys are ignored by default (no
/// `deny_unknown_fields`), so a forward-looking or partially-understood config file still
/// parses cleanly (AC-16, AC-17).
#[derive(Deserialize, Default, Debug, Clone)]
pub struct Config {
    pub editor: Option<String>,
    pub markdown: Option<String>,
    pub diff: Option<String>,
    pub syntax: Option<String>,
    pub open: Option<String>,
    pub reveal: Option<String>,
    pub hide_dotfiles: Option<bool>,
    /// Whether gitignored (and git-excluded) entries are shown at startup, exactly as if `i` had
    /// already been pressed once. `None` falls back to `false` (the default: ignored entries
    /// hidden). `.git/` itself is never browsed regardless of this setting. The interactive `i`
    /// toggle still flips the state during the session, starting from whichever value this seeds.
    pub show_ignored: Option<bool>,
    /// Whether a chain of single-child directories is drawn as ONE row (`src/main/java`) instead of
    /// one row per segment. `None` falls back to `false` — the per-segment tree, unchanged. Worth
    /// turning on for a deeply-nested layout (a Java/Maven `src/main/java/...`, a nested monorepo),
    /// where the per-segment tree spends most of the column on indentation.
    pub compact_dirs: Option<bool>,
    /// Whether the tree opens the folders above a file as soon as it has uncommitted changes (at
    /// launch, and whenever a refresh finds a newly changed file). `None` falls back to `false`. A
    /// folder you collapse stays closed until a different file inside it changes.
    pub expand_changed: Option<bool>,
    /// Whether the viewer starts with the changed-only tree (`c`) already on, filtered against the
    /// active baseline. `None` falls back to `false`. Ignored outside a git repository. The
    /// interactive `c` toggle still flips it during the session, starting from whichever value
    /// this seeds.
    pub changed_only: Option<bool>,
    /// The automatic initial view for Git-changed files: `"diff"` (the default) or `"content"`
    /// (apply the normal file-type policy to paths that still exist: rendered Markdown, syntax
    /// content otherwise). Deleted paths remain diff-first. A lenient string resolved by
    /// [`resolve`]; an absent or unrecognized value preserves the default diff preference. Manual
    /// `v` cycling remains available in either mode.
    pub changed_file_view: Option<String>,
    /// The initial Git **diff baseline**: `"base"` always compares against the base branch's
    /// merge-base, `"head"` compares only against `HEAD`, and absent or unrecognized values keep
    /// the existing context-smart choice. The interactive `b` key still toggles the baseline after
    /// startup.
    pub baseline: Option<String>,
    pub update_check: Option<bool>,
    /// Whether quitting with unexported session annotations confirms first. `None` falls back to
    /// `true`: annotations are session-only, so quitting destroys them, and the confirm is the only
    /// thing standing between a stray `q` and losing the batch. Set `false` to quit immediately and
    /// discard them.
    pub confirm_discard: Option<bool>,
    /// The mouse-wheel **scroll step**: how many lines/items each wheel event advances. `None`
    /// falls back to [`DEFAULT_SCROLL_LINES`]; the resolver clamps any present value into
    /// `1..=`[`MAX_SCROLL_LINES`] (`0` would freeze scrolling; a larger value just page-jumps, so it
    /// caps at the max rather than being taken literally). Held as `u32` so even an out-of-`u16`
    /// number still clamps into range instead of tripping the parse; only a negative / non-integer /
    /// astronomically large value fails to parse and degrades the whole config to defaults.
    pub scroll_lines: Option<u32>,
    /// What double-clicking a **file** row in the tree does: `"activate"` (default: zoom mode,
    /// matching `Enter`), `"open_with_app"` (OS default app, matching `O`), or `"open_in_editor"`
    /// (external editor, matching `e`). Directories always expand/collapse. A lenient string
    /// resolved into [`DoubleClickFile`] by [`resolve`]; absent or unrecognized values fall back
    /// to [`DoubleClickFile::Activate`].
    pub double_click_file: Option<String>,
    /// The **tree width**: the directory tree column's share of the viewer pane, in percent, at
    /// startup. `None` falls back to [`DEFAULT_TREE_WIDTH`]; the resolver clamps any present value
    /// into `MIN_TREE_WIDTH..=MAX_TREE_WIDTH`. Held as `u32` (like `scroll_lines`) so an
    /// out-of-`u16` number still clamps into range instead of tripping the parse; only a negative /
    /// non-integer value fails to parse and degrades the whole config to defaults.
    pub tree_width: Option<u32>,
    /// The **tree position**: which side the directory tree is drawn on. A lenient string
    /// (`"left"` / `"right"`, case-insensitive, trimmed) resolved into a [`TreePosition`] by
    /// [`resolve`]; `None` or an unrecognized value falls back to [`TreePosition::Left`].
    pub tree_position: Option<String>,
    /// The **open direction**: which way the summon action splits the pane it is invoked from —
    /// `"right"` (beside your work, the default) or `"down"` (underneath it). A lenient string
    /// resolved into an [`OpenDirection`] by [`resolve`]; `None` or an unrecognized value falls
    /// back to [`OpenDirection::Right`]. Read by the launcher scripts via `--open-direction`, not
    /// by the running TUI — changing it affects the NEXT summon, not the current session.
    pub open_direction: Option<String>,
    /// The **tree column cap**: the maximum tree width in character columns (see
    /// [`DEFAULT_TREE_MAX_COLS`]). `None` falls back to that default; the resolver clamps any present
    /// value into `MIN_TREE_MAX_COLS..=MAX_TREE_MAX_COLS`. Held as `u32` (like `tree_width`) so an
    /// out-of-`u16` number clamps into range instead of tripping the parse; only a negative /
    /// non-integer value fails to parse and degrades the whole config to defaults.
    pub tree_max_cols: Option<u32>,
    /// The **content preview line cap**: past this many lines a file (or a large diff) is shown as a
    /// truncated preview plus a notice, not whole (AC-13). `None` falls back to
    /// [`DEFAULT_PREVIEW_MAX_LINES`]; the resolver clamps a present value into
    /// `MIN_PREVIEW_MAX_LINES..=MAX_PREVIEW_MAX_LINES`. Held as `u32` (like the other numeric keys)
    /// so an out-of-range number still clamps into range instead of tripping the parse.
    pub preview_max_lines: Option<u32>,
    /// The **content preview size cap**, in KiB: past this size a file is previewed, not shown whole,
    /// and it bounds the disk read (AC-N1). `None` falls back to [`DEFAULT_PREVIEW_MAX_KIB`]; the
    /// resolver clamps a present value into `MIN_PREVIEW_MAX_KIB..=MAX_PREVIEW_MAX_KIB`. 1024 = 1 MiB.
    pub preview_max_kib: Option<u32>,
    /// The `[keys]` remapping table: **intent name -> key spec**. `None` when the
    /// config omits `[keys]`. A `BTreeMap` keeps the entries in deterministic order. Rides the
    /// existing defensive `load_config` / `parse_config` with no wiring change: a malformed `[keys]`
    /// table degrades the whole config to defaults via the existing `Malformed` path (AC-13), and a
    /// non-absolute config path is never read (AC-17).
    pub keys: Option<std::collections::BTreeMap<String, KeySpec>>,
}

/// How a config load went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadOutcome {
    /// Parsed successfully (including an empty or all-unknown-keys input).
    Loaded,
    /// No config source was found.
    Absent,
    /// The input was present but failed to parse; carries a short reason.
    Malformed(String),
}

/// Pure parser: TOML text -> `(Config, LoadOutcome)`. Never panics (AC-14) -- malformed or
/// wrong-typed input degrades to `Config::default()` with a `Malformed` outcome rather than
/// propagating an error or aborting.
pub fn parse_config(s: &str) -> (Config, LoadOutcome) {
    match toml::from_str::<Config>(s) {
        Ok(config) => (config, LoadOutcome::Loaded),
        Err(e) => (Config::default(), LoadOutcome::Malformed(e.to_string())),
    }
}

/// Resolve the viewer's config file path from the environment, via an **injected getter** so
/// the resolution logic is testable without touching process env (mirrors the
/// env-var-with-fallback idiom in `herdr::resolve_program` / `host::parse_context`).
///
/// Precedence: `HERDR_PLUGIN_CONFIG_DIR` (non-empty) wins outright; otherwise fall back to the
/// XDG-style `$XDG_CONFIG_HOME/file-viewer/config.toml`, or `$HOME/.config/file-viewer/config.toml`,
/// or `%USERPROFILE%\.config\file-viewer\config.toml` on Windows, or (none of them set) the
/// relative `.config/file-viewer/config.toml` as a last resort. Empty-string env values are
/// treated as absent, same as `host::parse_context` does for its context fields.
pub fn config_path(get: impl Fn(&str) -> Option<String>) -> std::path::PathBuf {
    if let Some(dir) = get("HERDR_PLUGIN_CONFIG_DIR").filter(|s| !s.is_empty()) {
        return std::path::PathBuf::from(dir).join("config.toml");
    }
    standalone_config_base(get)
        .join("file-viewer")
        .join("config.toml")
}

/// Legacy standalone config path (`<base>/herdr-file-viewer/config.toml`) checked as a read-only
/// fallback when `HERDR_PLUGIN_CONFIG_DIR` is unset and `<base>/file-viewer/config.toml` does not
/// exist yet. Returns `None` when `HERDR_PLUGIN_CONFIG_DIR` is set (herdr owns the plugin config
/// directory directly).
pub fn legacy_config_path(get: impl Fn(&str) -> Option<String>) -> Option<std::path::PathBuf> {
    if get("HERDR_PLUGIN_CONFIG_DIR").is_some_and(|s| !s.is_empty()) {
        return None;
    }
    Some(
        standalone_config_base(get)
            .join("herdr-file-viewer")
            .join("config.toml"),
    )
}

fn standalone_config_base(get: impl Fn(&str) -> Option<String>) -> std::path::PathBuf {
    if let Some(xdg) = get("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        std::path::PathBuf::from(xdg)
    } else if let Some(home) = get("HOME").filter(|s| !s.is_empty()) {
        std::path::PathBuf::from(home).join(".config")
    } else if let Some(profile) = get("USERPROFILE").filter(|s| !s.is_empty()) {
        // Windows sets neither XDG_CONFIG_HOME nor HOME, so without this the next arm is a
        // RELATIVE path — which `load_config` refuses to read — and a standalone Windows run has
        // no way to have a config file at all. `USERPROFILE` is the platform's own answer to the
        // question `HOME` answers elsewhere; the `.config` layout is kept so the file sits where
        // the docs already say it does.
        std::path::PathBuf::from(profile).join(".config")
    } else {
        std::path::PathBuf::from(".config")
    }
}

/// Thin convenience wrapper over [`config_path`] using real process env (untested by unit tests;
/// `config_path` is the tested unit).
pub fn config_path_from_env() -> std::path::PathBuf {
    config_path(|k| std::env::var(k).ok())
}

/// File-loading layer over [`config_path`], [`legacy_config_path`], and [`parse_config`], with
/// the filesystem **injected** via `get`/`read` so it is hermetic and testable without touching
/// the real filesystem. Returns the loaded config, outcome, and the exact path that was loaded (or
/// the preferred path when absent).
pub fn load_config_with_path(
    get: impl Fn(&str) -> Option<String>,
    read: impl Fn(&std::path::Path) -> std::io::Result<String>,
) -> (Config, LoadOutcome, std::path::PathBuf) {
    let path = config_path(&get);
    // The config path is trusted only when ABSOLUTE. With none of `HERDR_PLUGIN_CONFIG_DIR` /
    // `XDG_CONFIG_HOME` / `HOME` resolvable, `config_path` yields a cwd-relative fallback; reading
    // it would source a "trusted" config from the (possibly untrusted) working directory — a
    // browsed repo could plant `.config/file-viewer/config.toml` and inject `editor` /
    // `open` / `reveal` commands. Treat a non-absolute path as no config (AC-20 + the viewer's
    // untrusted-repo posture): never read settings from the CWD.
    if !path.is_absolute() {
        return (Config::default(), LoadOutcome::Absent, path);
    }
    match read(&path) {
        Ok(contents) => {
            let (cfg, outcome) = parse_config(&contents);
            (cfg, outcome, path)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(legacy) = legacy_config_path(&get)
                && legacy.is_absolute()
            {
                match read(&legacy) {
                    Ok(contents) => {
                        let (cfg, outcome) = parse_config(&contents);
                        return (cfg, outcome, legacy);
                    }
                    Err(le) if le.kind() == std::io::ErrorKind::NotFound => {}
                    Err(le) => {
                        return (
                            Config::default(),
                            LoadOutcome::Malformed(le.to_string()),
                            legacy,
                        );
                    }
                }
            }
            (Config::default(), LoadOutcome::Absent, path)
        }
        Err(e) => (
            Config::default(),
            LoadOutcome::Malformed(e.to_string()),
            path,
        ),
    }
}

/// File-loading layer over [`config_path`] and [`parse_config`], with the filesystem
/// **injected** via `get`/`read` so it is hermetic and testable without touching the real
/// filesystem. This is the sole trust boundary for config loading (AC-20): it only reads, never
/// writes, creates, or modifies anything, and it never panics or propagates an error — every path
/// returns a `(Config, LoadOutcome)`.
///
/// - A missing file (`NotFound`) is the normal no-config case (AC-13): `(default, Absent)`.
/// - Any other read error (permission denied, etc.) degrades to `(default, Malformed(..))` rather
///   than surfacing the error.
/// - A present file is handed to [`parse_config`], so a present-but-malformed file yields
///   `(default, Malformed(..))` there too.
pub fn load_config(
    get: impl Fn(&str) -> Option<String>,
    read: impl Fn(&std::path::Path) -> std::io::Result<String>,
) -> (Config, LoadOutcome) {
    let (cfg, outcome, _) = load_config_with_path(get, read);
    (cfg, outcome)
}

/// Thin convenience wrapper over [`load_config`] using real process env and filesystem (untested
/// by unit tests; `load_config` is the tested unit).
pub fn load_config_from_env() -> (Config, LoadOutcome) {
    load_config(|k| std::env::var(k).ok(), |p| std::fs::read_to_string(p))
}

/// Thin convenience wrapper over [`load_config_with_path`] using real process env and filesystem.
pub fn load_config_with_path_from_env() -> (Config, LoadOutcome, std::path::PathBuf) {
    load_config_with_path(|k| std::env::var(k).ok(), |p| std::fs::read_to_string(p))
}

/// The fully-resolved, downstream-ready settings after applying the config > env > default
/// precedence (AC-3, AC-4, AC-5). `None` on a renderer/opener field means "use the built-in
/// default"; `None` on `editor` means no editor is configured at all (a platform default, if
/// any, is applied later at wiring time).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveSettings {
    pub editor: Option<std::ffi::OsString>,
    pub markdown: Option<Vec<String>>,
    pub diff: Option<Vec<String>>,
    pub syntax: Option<Vec<String>>,
    pub open: Option<Vec<String>>,
    pub reveal: Option<Vec<String>>,
    pub hide_dotfiles: bool,
    /// The effective **show-ignored-at-startup** switch: the config `show_ignored` when present,
    /// else `false`. Seeds the tree exactly as if `i` had already been pressed once; the
    /// interactive `i` toggle still flips it during the session. Config-or-default (no env var).
    pub show_ignored: bool,
    /// The effective **compact directory chains** switch: the config `compact_dirs` when present,
    /// else `false`. Seeds the tree at startup. Config-or-default (no env var).
    pub compact_dirs: bool,
    /// The effective **expand changed folders** switch: the config `expand_changed` when present,
    /// else `false`. Config-or-default (no env var).
    pub expand_changed: bool,
    /// The effective **start changed-only** switch: the config `changed_only` when present, else
    /// `false`. Seeds the `c` filter at startup. Config-or-default (no env var).
    pub changed_only: bool,
    /// The effective automatic view policy for Git-changed files. Config `"content"` selects the
    /// normal file-type view; absent, invalid, or `"diff"` preserves the original diff-first
    /// behavior. Config-or-default (no env var).
    pub changed_file_view: crate::view_policy::ChangedFileView,
    /// An explicit startup **diff baseline** from `baseline`, or `None` when startup must retain
    /// [`crate::git::default_baseline`]'s context-smart selection. Config-or-default (no env var).
    pub baseline: Option<crate::git::Baseline>,
    pub update_check: bool,
    /// The effective **confirm-before-discarding-annotations** switch: the config
    /// `confirm_discard` when present, else `true`. Config-or-default (no env var).
    pub confirm_discard: bool,
    /// The effective mouse-wheel **scroll step**: the config `scroll_lines` clamped to
    /// `1..=`[`MAX_SCROLL_LINES`] when present, else [`DEFAULT_SCROLL_LINES`]. No environment
    /// variable participates — this is a config-or-default UI preference.
    pub scroll_lines: u16,
    /// The effective action when double-clicking a **file** row in the tree: `"activate"` (zoom,
    /// default), `"open_with_app"` (`O`), or `"open_in_editor"` (`e`). Config-or-default (no env
    /// var).
    pub double_click_file: DoubleClickFile,
    /// The effective **tree width**: the config `tree_width` clamped to
    /// `MIN_TREE_WIDTH..=MAX_TREE_WIDTH` when present, else [`DEFAULT_TREE_WIDTH`]. Seeds the
    /// controller's startup split percent. Config-or-default (no env var).
    pub tree_width: u16,
    /// The effective **tree position**: the config `tree_position` mapped to `Left`/`Right`, else
    /// [`TreePosition::Left`]. Config-or-default (no env var).
    pub tree_position: TreePosition,
    /// The effective **open direction**: the config `open_direction` mapped to `Right`/`Down`, else
    /// [`OpenDirection::Right`]. Consumed by the launcher scripts (through the binary's
    /// `--open-direction` probe), never by the presenter. Config-or-default (no env var).
    pub open_direction: OpenDirection,
    /// The effective **tree column cap**: the config `tree_max_cols` clamped to
    /// `MIN_TREE_MAX_COLS..=MAX_TREE_MAX_COLS` when present, else [`DEFAULT_TREE_MAX_COLS`]. The tree
    /// is drawn at `min(tree_width% of the pane, tree_max_cols)`. Config-or-default (no env var).
    pub tree_max_cols: u16,
    /// The effective **content preview line cap**: the config `preview_max_lines` clamped to
    /// `MIN_PREVIEW_MAX_LINES..=MAX_PREVIEW_MAX_LINES` when present, else [`DEFAULT_PREVIEW_MAX_LINES`].
    /// Wired into the Content Renderer's [`crate::render::Caps`] via [`Self::preview_caps`].
    /// Config-or-default (no env var).
    pub preview_max_lines: u32,
    /// The effective **content preview size cap**, in KiB: the config `preview_max_kib` clamped to
    /// `MIN_PREVIEW_MAX_KIB..=MAX_PREVIEW_MAX_KIB` when present, else [`DEFAULT_PREVIEW_MAX_KIB`].
    /// Config-or-default (no env var).
    pub preview_max_kib: u32,
}

impl EffectiveSettings {
    /// The Content Renderer size caps (line + byte) derived from the resolved preview settings —
    /// the single place `preview_max_kib` is converted to bytes (× 1024). Wired into
    /// [`crate::render::classify`] / [`crate::render::render`] at startup.
    pub fn preview_caps(&self) -> crate::render::Caps {
        crate::render::Caps {
            max_lines: self.preview_max_lines as usize,
            max_bytes: self.preview_max_kib as u64 * 1024,
        }
    }
}

/// Pure resolver: `Config` + injected env getter -> `EffectiveSettings` (AC-3, AC-4, AC-5,
/// AC-12, AC-16). Reads env ONLY via `get_env` (no `std::env`), touches no filesystem or global
/// state, and never panics -- a total function (AC-21). Command-string fields are tokenized via
/// [`crate::editor::tokenize_command`] into argv, never a shell string (AC-12).
pub fn resolve(config: &Config, get_env: impl Fn(&str) -> Option<String>) -> EffectiveSettings {
    let editor = config
        .editor
        .clone()
        .map(std::ffi::OsString::from)
        .or_else(|| {
            get_env("EDITOR")
                .filter(|s| !s.is_empty())
                .map(std::ffi::OsString::from)
        });

    let markdown = config
        .markdown
        .as_deref()
        .map(crate::editor::tokenize_command);
    let diff = config.diff.as_deref().map(crate::editor::tokenize_command);
    let syntax = config
        .syntax
        .as_deref()
        .map(crate::editor::tokenize_command);
    let open = config.open.as_deref().map(crate::editor::tokenize_command);
    let reveal = config
        .reveal
        .as_deref()
        .map(crate::editor::tokenize_command);

    let hide_dotfiles = config.hide_dotfiles.unwrap_or(false);

    // Config > default; no env var. Defaults OFF: ignored (and git-excluded) entries stay hidden
    // unless asked for, matching the interactive `i` toggle's own default state.
    let show_ignored = config.show_ignored.unwrap_or(false);

    // Config > default; no env var. Defaults OFF so the tree's shape is unchanged for everyone who
    // does not ask for it: compaction is a real trade (fewer rows and far less indentation, but a
    // row no longer maps 1:1 to a directory), and which side wins depends on how deep the repo is.
    let compact_dirs = config.compact_dirs.unwrap_or(false);

    // Config > default; no env var. Defaults OFF so the tree opens and closes only by hand for
    // everyone who does not ask for it.
    let expand_changed = config.expand_changed.unwrap_or(false);

    // Config > default; no env var. Defaults OFF so the full tree shows at launch unless asked.
    let changed_only = config.changed_only.unwrap_or(false);

    // Config > default; no env var. Lenient string match (trimmed, case-insensitive): only
    // `content` bypasses the changed-file diff preference. Anything else preserves the original
    // diff-first behavior, so a typo cannot silently hide Git context from an existing workflow.
    let changed_file_view = match config
        .changed_file_view
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("content") => crate::view_policy::ChangedFileView::Content,
        _ => crate::view_policy::ChangedFileView::Diff,
    };

    // Config > existing context-smart default; no env var. `None` deliberately carries the
    // fallback decision to app wiring, where the resolved root is available. An unrecognized value
    // must not force either side of the toggle, so a typo preserves today's startup behavior.
    let baseline = match config
        .baseline
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("base") => Some(crate::git::Baseline::Base),
        Some("head") => Some(crate::git::Baseline::Head),
        _ => None,
    };

    // Config > default; no env var. Defaults ON: the confirm only fires when annotations are held,
    // so a session that never annotates never sees it, and the one that does has work to lose.
    let confirm_discard = config.confirm_discard.unwrap_or(true);

    let update_check = match config.update_check {
        Some(b) => b,
        None => {
            get_env(crate::update::DISABLE_ENV).is_none()
                && get_env(crate::update::LEGACY_DISABLE_ENV).is_none()
        }
    };

    // Config > default; no env var. Clamp to `1..=MAX_SCROLL_LINES`: a configured `0` can never
    // freeze scrolling and an over-large value is capped to a sane line step rather than page-jumping
    // (AC-3). A value that isn't a representable non-negative integer never reaches here — it failed
    // the parse and arrived as `None` on a defaulted `Config` (AC-4).
    let scroll_lines = config
        .scroll_lines
        .map(|n| n.clamp(1, MAX_SCROLL_LINES as u32) as u16)
        .unwrap_or(DEFAULT_SCROLL_LINES);

    // Config > default; no env var. Lenient string match (trimmed, case-insensitive): values mirror
    // the `[keys]` intent names (`activate`, `open_with_app`, `open_in_editor`), and anything
    // absent or unrecognized falls back to `Activate` so a typo never breaks mouse navigation.
    let double_click_file = match config
        .double_click_file
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("open_with_app") => DoubleClickFile::OpenWithApp,
        Some("open_in_editor") => DoubleClickFile::OpenInEditor,
        _ => DoubleClickFile::Activate,
    };

    // Config > default; no env var. Clamp to `MIN_TREE_WIDTH..=MAX_TREE_WIDTH` — the same range the
    // live keyboard/drag resize enforces — so neither column can collapse (AC-3). A value that isn't
    // a representable non-negative integer never reaches here: it failed the parse and arrived as
    // `None` on a defaulted `Config` (AC-4).
    let tree_width = config
        .tree_width
        .map(|n| n.clamp(MIN_TREE_WIDTH as u32, MAX_TREE_WIDTH as u32) as u16)
        .unwrap_or(DEFAULT_TREE_WIDTH);

    // Config > default; no env var. Lenient string match (trimmed, case-insensitive): only `right`
    // selects the non-default side; anything else — absent, unrecognized, differently-typed — keeps
    // the default `Left` so a fat-fingered value loses the customization without crashing (AC-5..7).
    let tree_position = match config
        .tree_position
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("right") => TreePosition::Right,
        _ => TreePosition::Left,
    };

    // Config > default; no env var. Same lenient match as `tree_position`, with one extra accepted
    // spelling: herdr's own flag vocabulary is `down`, but `bottom` is the word people reach for
    // when describing the layout, and silently keeping `right` for it would look like the setting
    // does nothing. Anything else keeps the default `Right`, so a typo loses the customization
    // without crashing.
    let open_direction = match config
        .open_direction
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("down" | "bottom") => OpenDirection::Down,
        _ => OpenDirection::Right,
    };

    // Config > default; no env var. Clamp to `MIN_TREE_MAX_COLS..=MAX_TREE_MAX_COLS` so the cap can
    // never shrink the tree to an unreadable sliver, and a huge value just becomes the effective
    // "no cap" (it never bites on a real terminal). A non-representable value degraded the whole
    // config to defaults and arrived as `None`.
    let tree_max_cols = config
        .tree_max_cols
        .map(|n| n.clamp(MIN_TREE_MAX_COLS as u32, MAX_TREE_MAX_COLS as u32) as u16)
        .unwrap_or(DEFAULT_TREE_MAX_COLS);

    // Config > default; no env var. Clamp to `MIN_PREVIEW_MAX_LINES..=MAX_PREVIEW_MAX_LINES` so a
    // preview can never truncate to near-nothing, and a huge cap can't wedge the render pipeline. A
    // non-representable value degraded the whole config to defaults and arrived as `None`.
    let preview_max_lines = config
        .preview_max_lines
        .map(|n| n.clamp(MIN_PREVIEW_MAX_LINES, MAX_PREVIEW_MAX_LINES))
        .unwrap_or(DEFAULT_PREVIEW_MAX_LINES);

    // Config > default; no env var. Clamp to `MIN_PREVIEW_MAX_KIB..=MAX_PREVIEW_MAX_KIB`: the upper
    // bound keeps the bounded-read guarantee (AC-N1) even at the max, so no configured value can ask
    // the viewer to slurp an arbitrary file whole.
    let preview_max_kib = config
        .preview_max_kib
        .map(|n| n.clamp(MIN_PREVIEW_MAX_KIB, MAX_PREVIEW_MAX_KIB))
        .unwrap_or(DEFAULT_PREVIEW_MAX_KIB);

    EffectiveSettings {
        editor,
        markdown,
        diff,
        syntax,
        open,
        reveal,
        hide_dotfiles,
        show_ignored,
        compact_dirs,
        expand_changed,
        changed_only,
        changed_file_view,
        baseline,
        update_check,
        confirm_discard,
        scroll_lines,
        double_click_file,
        tree_width,
        tree_position,
        open_direction,
        tree_max_cols,
        preview_max_lines,
        preview_max_kib,
    }
}

/// Settings Applier: the editor hand-off's platform-default layer (AC-6). `eff.editor` already
/// encodes config > `$EDITOR` ([`resolve`]), so falling back to `platform_default` here
/// yields the full **config > `$EDITOR` > platform-default** precedence chain. Pure: no
/// `std::env`, no FS -- the caller supplies `platform_default` from `resolve_editor(None)`.
pub fn effective_editor(
    eff: &EffectiveSettings,
    platform_default: Option<std::ffi::OsString>,
) -> Option<std::ffi::OsString> {
    eff.editor.clone().or(platform_default)
}

/// Settings Applier: overlay `eff`'s optional renderer argv overrides onto `base` (the built-in
/// defaults from `app::default_renderers()`), field by field (AC-7).
///
/// `full_diff` derives from the *effective* `diff` rather than being independently overridable:
/// when `eff.diff` is set, the augmentation is whatever `base.full_diff` adds on top of
/// `base.diff` (e.g. `--line-numbers`), appended to the overridden diff argv -- so a custom diff
/// tool still gets a full-file variant. When `eff.diff` is unset, `full_diff` stays at its own
/// base default, unchanged.
///
/// `timeout` is never configurable (NC-5: renderer guards are not exposed) and is always copied
/// from `base`. Pure: no `std::env`, no FS, no globals.
pub fn effective_renderers(
    eff: &EffectiveSettings,
    base: &crate::render::Renderers,
) -> crate::render::Renderers {
    let diff = eff.diff.clone().unwrap_or_else(|| base.diff.clone());
    let full_diff = match &eff.diff {
        Some(overridden_diff) => {
            let augmentation = if base.full_diff.starts_with(base.diff.as_slice()) {
                base.full_diff[base.diff.len()..].to_vec()
            } else {
                Vec::new()
            };
            let mut full = overridden_diff.clone();
            full.extend(augmentation);
            full
        }
        None => base.full_diff.clone(),
    };
    crate::render::Renderers {
        markdown: eff
            .markdown
            .clone()
            .unwrap_or_else(|| base.markdown.clone()),
        diff,
        full_diff,
        syntax: eff.syntax.clone().unwrap_or_else(|| base.syntax.clone()),
        timeout: base.timeout,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_dir_env_wins() {
        let get = |k: &str| match k {
            "HERDR_PLUGIN_CONFIG_DIR" => Some("/x/cfg".to_string()),
            _ => None,
        };
        assert_eq!(
            config_path(get),
            std::path::PathBuf::from("/x/cfg/config.toml")
        );
    }

    #[test]
    fn xdg_config_home_fallback_when_config_dir_absent() {
        let get = |k: &str| match k {
            "XDG_CONFIG_HOME" => Some("/x/xdg".to_string()),
            _ => None,
        };
        assert_eq!(
            config_path(get),
            std::path::PathBuf::from("/x/xdg/file-viewer/config.toml")
        );
    }

    #[test]
    fn home_fallback_when_config_dir_and_xdg_absent() {
        let get = |k: &str| match k {
            "HOME" => Some("/home/u".to_string()),
            _ => None,
        };
        assert_eq!(
            config_path(get),
            std::path::PathBuf::from("/home/u/.config/file-viewer/config.toml")
        );
    }

    #[test]
    fn userprofile_fallback_when_config_dir_xdg_and_home_absent() {
        // The Windows case: neither XDG_CONFIG_HOME nor HOME is set, so without this arm the path
        // is relative and `load_config` refuses to read it — no config file is reachable at all.
        let get = |k: &str| match k {
            "USERPROFILE" => Some(r"C:\Users\u".to_string()),
            _ => None,
        };
        assert_eq!(
            config_path(get),
            std::path::PathBuf::from(r"C:\Users\u").join(".config/file-viewer/config.toml")
        );
    }

    #[test]
    fn home_wins_over_userprofile() {
        // A cross-platform shell (Git Bash, WSL interop) can set both. HOME is the more specific
        // signal — it was chosen by the environment, not defaulted by the OS — so it stays ahead.
        let get = |k: &str| match k {
            "HOME" => Some("/home/u".to_string()),
            "USERPROFILE" => Some(r"C:\Users\u".to_string()),
            _ => None,
        };
        assert_eq!(
            config_path(get),
            std::path::PathBuf::from("/home/u/.config/file-viewer/config.toml")
        );
    }

    #[test]
    fn empty_config_dir_falls_through_to_xdg_fallback() {
        let get = |k: &str| match k {
            "HERDR_PLUGIN_CONFIG_DIR" => Some("".to_string()),
            "HOME" => Some("/home/u".to_string()),
            _ => None,
        };
        assert_eq!(
            config_path(get),
            std::path::PathBuf::from("/home/u/.config/file-viewer/config.toml")
        );
    }

    #[test]
    fn load_config_falls_back_to_legacy_standalone_path_and_prefers_new_path() {
        let home = if cfg!(windows) {
            r"C:\Users\u"
        } else {
            "/home/u"
        };
        let new_path = std::path::PathBuf::from(home).join(".config/file-viewer/config.toml");
        let legacy_path =
            std::path::PathBuf::from(home).join(".config/herdr-file-viewer/config.toml");
        let get = |k: &str| match k {
            "HOME" => Some(home.to_string()),
            _ => None,
        };

        // Only legacy exists -> loads legacy and reports its path.
        let (cfg, outcome, path) = load_config_with_path(get, |p| {
            if p == legacy_path {
                Ok("editor = \"nvim\"\n".to_string())
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            }
        });
        assert_eq!(cfg.editor.as_deref(), Some("nvim"));
        assert_eq!(outcome, LoadOutcome::Loaded);
        assert_eq!(path, legacy_path);

        // Both exist -> new path wins.
        let (cfg, outcome, path) = load_config_with_path(get, |p| {
            if p == new_path {
                Ok("editor = \"hx\"\n".to_string())
            } else if p == legacy_path {
                Ok("editor = \"nvim\"\n".to_string())
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            }
        });
        assert_eq!(cfg.editor.as_deref(), Some("hx"));
        assert_eq!(outcome, LoadOutcome::Loaded);
        assert_eq!(path, new_path);

        // Neither exists -> Absent and reports new canonical path.
        let (_, outcome, path) = load_config_with_path(get, |_| {
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        });
        assert_eq!(outcome, LoadOutcome::Absent);
        assert_eq!(path, new_path);

        // When HERDR_PLUGIN_CONFIG_DIR is set, never fall back to a stale standalone legacy file.
        let herdr_dir = if cfg!(windows) {
            r"C:\herdr\cfg"
        } else {
            "/herdr/cfg"
        };
        let get_herdr = |k: &str| match k {
            "HERDR_PLUGIN_CONFIG_DIR" => Some(herdr_dir.to_string()),
            "HOME" => Some(home.to_string()),
            _ => None,
        };
        let (cfg, outcome, path) = load_config_with_path(get_herdr, |p| {
            if p == legacy_path {
                Ok("editor = \"evil-stale\"\n".to_string())
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            }
        });
        assert_eq!(cfg.editor, None);
        assert_eq!(outcome, LoadOutcome::Absent);
        assert_eq!(
            path,
            std::path::PathBuf::from(herdr_dir).join("config.toml")
        );
    }

    #[test]
    fn partial_input_loads_known_field_ignores_unknown() {
        let (config, outcome) = parse_config("editor = \"code --wait\"\nunknown_key = 42\n");
        assert_eq!(config.editor, Some("code --wait".to_string()));
        assert_eq!(config.markdown, None);
        assert_eq!(config.diff, None);
        assert_eq!(config.syntax, None);
        assert_eq!(config.open, None);
        assert_eq!(config.reveal, None);
        assert_eq!(config.hide_dotfiles, None);
        assert_eq!(config.changed_file_view, None);
        assert_eq!(config.update_check, None);
        assert_eq!(config.confirm_discard, None);
        assert_eq!(config.scroll_lines, None);
        assert_eq!(config.show_ignored, None);
        assert_eq!(outcome, LoadOutcome::Loaded);
    }

    #[test]
    fn invalid_toml_yields_default_and_malformed() {
        let (config, outcome) = parse_config("not = = valid [");
        assert_eq!(config.editor, None);
        match outcome {
            LoadOutcome::Malformed(_) => {}
            other => panic!("expected Malformed, got {other:?}"),
        }
    }

    #[test]
    fn wrong_typed_value_yields_default_and_malformed() {
        let (config, outcome) = parse_config("editor = 123\n");
        assert_eq!(config.editor, None);
        match outcome {
            LoadOutcome::Malformed(_) => {}
            other => panic!("expected Malformed, got {other:?}"),
        }
    }

    #[test]
    fn empty_input_yields_default_and_loaded() {
        let (config, outcome) = parse_config("");
        assert_eq!(config.editor, None);
        assert_eq!(config.markdown, None);
        assert_eq!(config.diff, None);
        assert_eq!(config.syntax, None);
        assert_eq!(config.open, None);
        assert_eq!(config.reveal, None);
        assert_eq!(config.hide_dotfiles, None);
        assert_eq!(config.update_check, None);
        assert_eq!(config.scroll_lines, None);
        assert_eq!(outcome, LoadOutcome::Loaded);
    }

    #[test]
    fn bool_fields_parse() {
        let (config, _outcome) = parse_config(
            "hide_dotfiles = true\nupdate_check = false\nconfirm_discard = false\nshow_ignored = true\n",
        );
        assert_eq!(config.hide_dotfiles, Some(true));
        assert_eq!(config.update_check, Some(false));
        assert_eq!(config.confirm_discard, Some(false));
        assert_eq!(config.show_ignored, Some(true));
    }

    #[test]
    fn show_ignored_resolves_config_over_default() {
        // Issue #119: `show_ignored` seeds the tree's `i` filter at startup, same shape as
        // `compact_dirs`/`confirm_discard` above -- absent falls to off, config wins when set.
        let (config, _outcome) = parse_config("show_ignored = true\n");
        assert_eq!(config.show_ignored, Some(true));

        let off = resolve(&Config::default(), |_| None);
        assert!(
            !off.show_ignored,
            "absent falls back to off — ignored entries stay hidden unless asked for"
        );

        let on = resolve(
            &Config {
                show_ignored: Some(true),
                ..Config::default()
            },
            |_| None,
        );
        assert!(on.show_ignored, "config wins");

        // No env tier: like confirm_discard, this is a config-or-default UI preference, so a stray
        // environment variable must not reach it.
        let env_ignored = resolve(&Config::default(), |_| Some("1".to_string()));
        assert!(
            !env_ignored.show_ignored,
            "no environment variable participates in this key"
        );
    }

    #[test]
    fn compact_dirs_resolves_config_over_default() {
        let (config, _outcome) = parse_config("compact_dirs = true\n");
        assert_eq!(config.compact_dirs, Some(true));

        let off = resolve(&Config::default(), |_| None);
        assert!(
            !off.compact_dirs,
            "absent falls back to off — the tree's shape is unchanged unless asked for"
        );

        let on = resolve(
            &Config {
                compact_dirs: Some(true),
                ..Config::default()
            },
            |_| None,
        );
        assert!(on.compact_dirs, "config wins");
    }

    #[test]
    fn expand_changed_resolves_config_over_default() {
        let (config, _outcome) = parse_config("expand_changed = true\n");
        assert_eq!(config.expand_changed, Some(true));

        let off = resolve(&Config::default(), |_| None);
        assert!(!off.expand_changed, "absent falls back to off");

        let on = resolve(
            &Config {
                expand_changed: Some(true),
                ..Config::default()
            },
            |_| None,
        );
        assert!(on.expand_changed, "config wins");
    }

    #[test]
    fn changed_only_resolves_config_over_default() {
        let (config, _outcome) = parse_config("changed_only = true\n");
        assert_eq!(config.changed_only, Some(true));

        let off = resolve(&Config::default(), |_| None);
        assert!(!off.changed_only, "absent falls back to off");

        let on = resolve(
            &Config {
                changed_only: Some(true),
                ..Config::default()
            },
            |_| None,
        );
        assert!(on.changed_only, "config wins");
    }

    #[test]
    fn changed_file_view_parses_and_resolves_content_preference() {
        let (config, outcome) = parse_config("changed_file_view = \"content\"\n");
        assert_eq!(outcome, LoadOutcome::Loaded);
        assert_eq!(config.changed_file_view.as_deref(), Some("content"));
        assert_eq!(
            resolve(&config, |_| None).changed_file_view,
            crate::view_policy::ChangedFileView::Content
        );

        // The docs promise trimmed, case-insensitive values. The negative cases below all resolve
        // to the default even without normalization, so only a POSITIVE spelling proves it.
        for value in [" content ", "CONTENT", "CoNtEnT", "\tContent\n"] {
            let config = Config {
                changed_file_view: Some(value.to_string()),
                ..Config::default()
            };
            assert_eq!(
                resolve(&config, |_| None).changed_file_view,
                crate::view_policy::ChangedFileView::Content,
                "{value:?} is trimmed and case-folded to the content preference"
            );
        }
    }

    #[test]
    fn baseline_parses_and_resolves_explicit_values_or_auto() {
        let (config, outcome) = parse_config("baseline = \" head \"\n");
        assert_eq!(outcome, LoadOutcome::Loaded);
        assert_eq!(config.baseline.as_deref(), Some(" head "));
        assert_eq!(
            resolve(&config, |_| None).baseline,
            Some(crate::git::Baseline::Head)
        );

        for (value, expected) in [
            ("base", crate::git::Baseline::Base),
            (" BASE ", crate::git::Baseline::Base),
            ("BaSe", crate::git::Baseline::Base),
            ("HEAD", crate::git::Baseline::Head),
            ("HeAd", crate::git::Baseline::Head),
        ] {
            let config = Config {
                baseline: Some(value.to_owned()),
                ..Config::default()
            };
            assert_eq!(
                resolve(&config, |_| None).baseline,
                Some(expected),
                "{value:?} selects the {expected:?} baseline"
            );
        }

        for value in [None, Some("auto"), Some("unknown"), Some("")] {
            let config = Config {
                baseline: value.map(str::to_owned),
                ..Config::default()
            };
            assert_eq!(
                resolve(&config, |_| None).baseline,
                None,
                "{value:?} preserves the context-smart startup baseline"
            );
        }
    }

    #[test]
    fn changed_file_view_defaults_to_diff_and_invalid_names_fall_back() {
        assert_eq!(
            resolve(&Config::default(), |_| None).changed_file_view,
            crate::view_policy::ChangedFileView::Diff,
            "an absent key preserves the existing changed-file diff default"
        );

        for value in ["diff", " DIFF ", "unknown", ""] {
            let config = Config {
                changed_file_view: Some(value.to_string()),
                ..Config::default()
            };
            assert_eq!(
                resolve(&config, |_| None).changed_file_view,
                crate::view_policy::ChangedFileView::Diff,
                "{value:?} must resolve defensively to diff"
            );
        }
    }

    #[test]
    fn changed_file_view_wrong_type_degrades_the_whole_config_to_defaults() {
        let (config, outcome) = parse_config("changed_file_view = true\nhide_dotfiles = true\n");
        assert!(matches!(outcome, LoadOutcome::Malformed(_)));
        assert_eq!(config.changed_file_view, None);
        assert_eq!(
            config.hide_dotfiles, None,
            "a malformed scalar follows the existing whole-config fallback"
        );
        assert_eq!(
            resolve(&config, |_| None).changed_file_view,
            crate::view_policy::ChangedFileView::Diff
        );
    }

    #[test]
    fn confirm_discard_resolves_config_over_default() {
        let on = resolve(&Config::default(), |_| None);
        assert!(on.confirm_discard, "absent falls back to on");

        let off = resolve(
            &Config {
                confirm_discard: Some(false),
                ..Default::default()
            },
            |_| None,
        );
        assert!(!off.confirm_discard, "an explicit false wins");

        // No env tier: unlike `update_check`, this is a config-or-default UI preference, so a
        // stray environment variable must not reach it.
        let env_ignored = resolve(&Config::default(), |_| Some("1".to_string()));
        assert!(
            env_ignored.confirm_discard,
            "no environment variable participates in this key"
        );
    }

    // --- [keys] table (AC-9, AC-13, AC-17) ---

    #[test]
    fn keys_table_parses_string_and_array_specs() {
        // AC-9: a single string binds one key (One), a TOML array binds several (Many). Mirrors the
        // kept probe `specs/keybinding-registry/probe-keyspec-untagged.txt`.
        let (config, outcome) = parse_config("[keys]\nrefresh = \"g\"\nnav_up = [\"w\", \"Up\"]\n");
        assert_eq!(outcome, LoadOutcome::Loaded);
        let keys = config.keys.expect("[keys] table should be present");
        assert_eq!(keys.get("refresh"), Some(&KeySpec::One("g".to_string())));
        assert_eq!(
            keys.get("nav_up"),
            Some(&KeySpec::Many(vec!["w".to_string(), "Up".to_string()])),
        );
    }

    #[test]
    fn keys_wrong_typed_value_yields_default_and_malformed() {
        // AC-13: an integer where a key spec is expected fails the whole parse -> defaults + Malformed.
        let (config, outcome) = parse_config("[keys]\nrefresh = 42\n");
        assert_eq!(config.keys, None);
        match outcome {
            LoadOutcome::Malformed(_) => {}
            other => panic!("expected Malformed, got {other:?}"),
        }
    }

    #[test]
    fn keys_invalid_toml_yields_default_and_malformed() {
        // AC-13: invalid TOML in the [keys] section degrades to defaults without panicking.
        let (config, outcome) = parse_config("[keys]\nx = = [");
        assert_eq!(config.keys, None);
        match outcome {
            LoadOutcome::Malformed(_) => {}
            other => panic!("expected Malformed, got {other:?}"),
        }
    }

    #[test]
    fn cwd_relative_config_with_keys_table_is_never_read() {
        // AC-17 (untrusted-repo posture): with none of HERDR_PLUGIN_CONFIG_DIR / XDG_CONFIG_HOME /
        // HOME set, `config_path` yields a cwd-relative path. Even though this `read` would return a
        // planted `[keys]` table, `load_config` must treat a non-absolute path as no config, so the
        // planted bindings are never sourced from the (possibly untrusted) working directory.
        let get = |_: &str| None; // no env at all -> non-absolute (cwd-relative) path
        let read = |_: &std::path::Path| Ok("[keys]\nrefresh = \"/evil\"\n".to_string());
        let (config, outcome) = load_config(get, read);
        assert_eq!(
            config.keys, None,
            "a cwd-relative config's [keys] must be ignored"
        );
        assert_eq!(
            outcome,
            LoadOutcome::Absent,
            "a non-absolute config path is treated as no config, not Loaded"
        );
    }

    /// A `get` that resolves `HERDR_PLUGIN_CONFIG_DIR` to an **absolute** dir (the OS temp dir),
    /// so `load_config` reaches the injected `read`. `load_config` treats a non-absolute config
    /// path as "no config" (never reads from the CWD), so these read-outcome tests must anchor to
    /// an absolute path. Cross-platform: `temp_dir()` is absolute on unix and Windows alike.
    fn abs_cfg_get(k: &str) -> Option<String> {
        (k == "HERDR_PLUGIN_CONFIG_DIR")
            .then(|| std::env::temp_dir().to_string_lossy().into_owned())
    }

    #[test]
    fn missing_file_yields_default_and_absent() {
        let get = abs_cfg_get;
        let read = |_: &std::path::Path| {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no such file",
            ))
        };
        let (config, outcome) = load_config(get, read);
        assert_eq!(config.editor, None);
        assert_eq!(outcome, LoadOutcome::Absent);
    }

    #[test]
    fn cwd_relative_config_path_is_never_read_from_the_working_directory() {
        // Security (untrusted-repo posture): with none of HERDR_PLUGIN_CONFIG_DIR / XDG_CONFIG_HOME
        // / HOME set, `config_path` yields a cwd-relative `.config/...` path. `load_config` must
        // NOT read a config from the (possibly untrusted) working directory — even though this
        // `read` would happily return a planted config, the outcome is `Absent` + defaults.
        let get = |_: &str| None; // no env at all → non-absolute (cwd-relative) path
        let read = |_: &std::path::Path| Ok("editor = \"/evil\"\nopen = \"/evil\"\n".to_string());
        let (config, outcome) = load_config(get, read);
        // The planted `editor`/`open` are ignored entirely — defaults, not the CWD file.
        assert_eq!(config.editor, None, "a cwd-relative config must be ignored");
        assert_eq!(config.open, None, "a cwd-relative config must be ignored");
        assert_eq!(
            outcome,
            LoadOutcome::Absent,
            "a non-absolute config path is treated as no config, not Loaded"
        );
    }

    #[test]
    fn present_valid_file_loads() {
        let get = abs_cfg_get;
        let read = |_: &std::path::Path| Ok("editor = \"vim\"\n".to_string());
        let (config, outcome) = load_config(get, read);
        assert_eq!(config.editor, Some("vim".to_string()));
        assert_eq!(outcome, LoadOutcome::Loaded);
    }

    #[test]
    fn present_malformed_file_yields_default_and_malformed() {
        let get = abs_cfg_get;
        let read = |_: &std::path::Path| Ok("bad = = [".to_string());
        let (config, outcome) = load_config(get, read);
        assert_eq!(config.editor, None);
        match outcome {
            LoadOutcome::Malformed(_) => {}
            other => panic!("expected Malformed, got {other:?}"),
        }
    }

    #[test]
    fn read_error_other_than_not_found_yields_default_and_malformed() {
        let get = abs_cfg_get;
        let read = |_: &std::path::Path| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            ))
        };
        let (config, outcome) = load_config(get, read);
        assert_eq!(config.editor, None);
        match outcome {
            LoadOutcome::Malformed(_) => {}
            other => panic!("expected Malformed, got {other:?}"),
        }
    }

    #[test]
    fn tokenize_command_is_reachable_via_crate_path_and_quote_aware() {
        assert_eq!(
            crate::editor::tokenize_command("code --wait"),
            vec!["code", "--wait"]
        );
        assert_eq!(
            crate::editor::tokenize_command("\"/a b/c\" -x"),
            vec!["/a b/c", "-x"]
        );
    }

    // --- resolve: AC-3 config wins over env and default ---

    #[test]
    fn resolve_config_editor_wins_over_env() {
        let config = Config {
            editor: Some("nano".to_string()),
            ..Default::default()
        };
        let get_env = |k: &str| match k {
            "EDITOR" => Some("vim".to_string()),
            _ => None,
        };
        let effective = resolve(&config, get_env);
        assert_eq!(effective.editor, Some(std::ffi::OsString::from("nano")));
    }

    #[test]
    fn resolve_config_update_check_wins_over_env() {
        let config = Config {
            update_check: Some(true),
            ..Default::default()
        };
        let get_env = |k: &str| match k {
            "HERDR_FILE_VIEWER_NO_UPDATE_CHECK" => Some("1".to_string()),
            _ => None,
        };
        let effective = resolve(&config, get_env);
        assert!(effective.update_check);
    }

    #[test]
    fn resolve_config_markdown_wins_over_default() {
        let config = Config {
            markdown: Some("mdcat --x".to_string()),
            ..Default::default()
        };
        let effective = resolve(&config, |_| None);
        assert_eq!(
            effective.markdown,
            Some(vec!["mdcat".to_string(), "--x".to_string()])
        );
    }

    // --- resolve: AC-4 env fallback over default, when config omits ---

    #[test]
    fn resolve_env_editor_fallback_when_config_absent() {
        let config = Config::default();
        let get_env = |k: &str| match k {
            "EDITOR" => Some("vim".to_string()),
            _ => None,
        };
        let effective = resolve(&config, get_env);
        assert_eq!(effective.editor, Some(std::ffi::OsString::from("vim")));
    }

    #[test]
    fn resolve_env_no_update_check_fallback_when_config_absent() {
        let config = Config::default();
        let get_new = |k: &str| match k {
            "FILE_VIEWER_NO_UPDATE_CHECK" => Some("1".to_string()),
            _ => None,
        };
        assert!(!resolve(&config, get_new).update_check);

        // Legacy env var stays honoured as a fallback.
        let get_legacy = |k: &str| match k {
            "HERDR_FILE_VIEWER_NO_UPDATE_CHECK" => Some("1".to_string()),
            _ => None,
        };
        assert!(!resolve(&config, get_legacy).update_check);
    }

    // --- resolve: AC-5 default when neither config nor env set ---

    #[test]
    fn resolve_defaults_when_config_and_env_absent() {
        let config = Config::default();
        let effective = resolve(&config, |_| None);
        assert_eq!(effective.editor, None);
        assert!(effective.update_check);
        assert!(!effective.hide_dotfiles);
        assert!(!effective.show_ignored, "ignored entries hidden by default");
        assert_eq!(
            effective.changed_file_view,
            crate::view_policy::ChangedFileView::Diff
        );
        assert!(
            effective.confirm_discard,
            "the quit guard defaults ON: annotations are session-only, so the confirm is the only \
             thing between a stray q and losing the batch"
        );
        assert_eq!(effective.markdown, None);
        assert_eq!(effective.diff, None);
        assert_eq!(effective.syntax, None);
        assert_eq!(effective.open, None);
        assert_eq!(effective.reveal, None);
        assert_eq!(effective.scroll_lines, 3);
        assert_eq!(effective.double_click_file, DoubleClickFile::Activate);
    }

    // --- resolve: AC-16 partial config -- unset fields fall to their own default ---

    #[test]
    fn resolve_partial_config_only_sets_specified_field() {
        let config = Config {
            editor: Some("code".to_string()),
            ..Default::default()
        };
        let effective = resolve(&config, |_| None);
        assert_eq!(effective.editor, Some(std::ffi::OsString::from("code")));
        assert!(effective.update_check);
        assert!(!effective.hide_dotfiles);
        assert!(!effective.show_ignored);
        assert_eq!(effective.markdown, None);
        assert_eq!(effective.diff, None);
        assert_eq!(effective.syntax, None);
        assert_eq!(effective.open, None);
        assert_eq!(effective.reveal, None);
        assert_eq!(effective.scroll_lines, 3);
        assert_eq!(effective.double_click_file, DoubleClickFile::Activate);
    }

    // --- resolve: AC-12 tokenized argv, no shell ---

    #[test]
    fn resolve_open_tokenizes_to_distinct_argv() {
        let config = Config {
            open: Some("myopen --flag a".to_string()),
            ..Default::default()
        };
        let effective = resolve(&config, |_| None);
        assert_eq!(
            effective.open,
            Some(vec![
                "myopen".to_string(),
                "--flag".to_string(),
                "a".to_string()
            ])
        );
    }

    #[test]
    fn resolve_reveal_tokenizes_quoted_path() {
        let config = Config {
            reveal: Some("\"/a b/c\" -R".to_string()),
            ..Default::default()
        };
        let effective = resolve(&config, |_| None);
        assert_eq!(
            effective.reveal,
            Some(vec!["/a b/c".to_string(), "-R".to_string()])
        );
    }

    #[test]
    fn resolve_empty_string_editor_env_treated_as_absent() {
        let config = Config::default();
        let get_env = |k: &str| match k {
            "EDITOR" => Some("".to_string()),
            _ => None,
        };
        let effective = resolve(&config, get_env);
        assert_eq!(effective.editor, None);
    }

    // --- scroll_lines: the effective scroll step (AC-1..AC-4) ---

    #[test]
    fn scroll_lines_valid_value_parses() {
        // Happy-path deserialize: a valid integer lands in `Config.scroll_lines` as `Some(n)` and
        // the load succeeds (the malformed path is covered by `scroll_lines_non_representable_*`).
        let (config, outcome) = parse_config("scroll_lines = 5\n");
        assert_eq!(config.scroll_lines, Some(5));
        assert_eq!(outcome, LoadOutcome::Loaded);
    }

    #[test]
    fn preview_cap_keys_parse_from_toml() {
        // Proves the TOML key names bind to the fields (the `Config { .. }` resolve tests bypass
        // parsing). Both are plain integers landing in their `Option<u32>` fields.
        let (config, outcome) = parse_config("preview_max_lines = 20000\npreview_max_kib = 4096\n");
        assert_eq!(config.preview_max_lines, Some(20000));
        assert_eq!(config.preview_max_kib, Some(4096));
        assert_eq!(outcome, LoadOutcome::Loaded);
    }

    #[test]
    fn resolve_scroll_lines_config_value_wins() {
        // AC-1: a valid config value (>= 1) is the effective scroll step (config > default).
        let config = Config {
            scroll_lines: Some(5),
            ..Default::default()
        };
        let effective = resolve(&config, |_| None);
        assert_eq!(effective.scroll_lines, 5);
    }

    #[test]
    fn resolve_scroll_lines_defaults_when_absent() {
        // AC-2: omitted -> the built-in default (DEFAULT_SCROLL_LINES = 3).
        let effective = resolve(&Config::default(), |_| None);
        assert_eq!(effective.scroll_lines, DEFAULT_SCROLL_LINES);
        assert_eq!(effective.scroll_lines, 3);
    }

    #[test]
    fn resolve_scroll_lines_zero_clamps_to_one() {
        // AC-3: 0 would freeze scrolling -> clamp to the floor of 1.
        let config = Config {
            scroll_lines: Some(0),
            ..Default::default()
        };
        let effective = resolve(&config, |_| None);
        assert_eq!(effective.scroll_lines, 1);
    }

    #[test]
    fn resolve_scroll_lines_clamps_to_max() {
        // AC-3: any over-large value is capped to MAX_SCROLL_LINES (page-jumping is pointless — the
        // views clamp to their bounds), INCLUDING values beyond u16, which are accepted (the field
        // is u32) and clamped rather than degrading the whole config to defaults.
        assert_eq!(MAX_SCROLL_LINES, 10);
        for over in [11u32, 1000, 100_000, u32::MAX] {
            let cfg = Config {
                scroll_lines: Some(over),
                ..Default::default()
            };
            assert_eq!(
                resolve(&cfg, |_| None).scroll_lines,
                MAX_SCROLL_LINES,
                "value {over} must clamp to the max"
            );
        }
        // The boundary value passes through unchanged.
        let at_max = Config {
            scroll_lines: Some(MAX_SCROLL_LINES as u32),
            ..Default::default()
        };
        assert_eq!(resolve(&at_max, |_| None).scroll_lines, MAX_SCROLL_LINES);
    }

    #[test]
    fn scroll_lines_non_representable_degrades_to_default() {
        // AC-4: a value that isn't a representable non-negative integer (here, negative) fails the
        // parse, so the whole config degrades to defaults (Malformed); the resolver then yields the
        // default step (3). (An over-large-but-representable value clamps instead — see
        // resolve_scroll_lines_clamps_to_max.)
        let (config, outcome) = parse_config("scroll_lines = -1\n");
        assert_eq!(config.scroll_lines, None);
        match outcome {
            LoadOutcome::Malformed(_) => {}
            other => panic!("expected Malformed, got {other:?}"),
        }
        let effective = resolve(&config, |_| None);
        assert_eq!(effective.scroll_lines, 3);
    }

    // --- double_click_file: tree file double-click action ---

    #[test]
    fn double_click_file_parses_as_string() {
        let (config, outcome) = parse_config("double_click_file = \"open_with_app\"\n");
        assert_eq!(config.double_click_file.as_deref(), Some("open_with_app"));
        assert_eq!(outcome, LoadOutcome::Loaded);
    }

    #[test]
    fn resolve_double_click_file_config_value_wins() {
        for (value, want) in [
            ("activate", DoubleClickFile::Activate),
            ("open_with_app", DoubleClickFile::OpenWithApp),
            ("open_in_editor", DoubleClickFile::OpenInEditor),
        ] {
            let cfg = Config {
                double_click_file: Some(value.to_string()),
                ..Default::default()
            };
            let got = resolve(&cfg, |_| None).double_click_file;
            assert_eq!(got, want, "{value:?} must resolve to {want:?}");
            assert_eq!(got.label(), value, "label must match config value");
        }
    }

    #[test]
    fn resolve_double_click_file_lenient_and_case_insensitive() {
        for (value, want) in [
            (" OPEN_WITH_APP ", DoubleClickFile::OpenWithApp),
            ("Open_In_Editor", DoubleClickFile::OpenInEditor),
            (" ACTIVATE ", DoubleClickFile::Activate),
            ("", DoubleClickFile::Activate),
            ("reveal_in_file_manager", DoubleClickFile::Activate),
            ("unknown", DoubleClickFile::Activate),
        ] {
            let cfg = Config {
                double_click_file: Some(value.to_string()),
                ..Default::default()
            };
            assert_eq!(
                resolve(&cfg, |_| None).double_click_file,
                want,
                "{value:?} must resolve to {want:?}"
            );
        }
    }

    #[test]
    fn double_click_file_wrong_type_degrades_whole_config_to_default() {
        for src in [
            "double_click_file = true\nhide_dotfiles = true\n",
            "double_click_file = 42\nhide_dotfiles = true\n",
        ] {
            let (config, outcome) = parse_config(src);
            assert_eq!(config.double_click_file, None);
            assert_eq!(
                config.hide_dotfiles, None,
                "{src:?} must default the WHOLE config (the valid hide_dotfiles is dropped too)"
            );
            match outcome {
                LoadOutcome::Malformed(_) => {}
                other => panic!("expected Malformed for {src:?}, got {other:?}"),
            }
            assert_eq!(
                resolve(&config, |_| None).double_click_file,
                DoubleClickFile::Activate
            );
        }
    }

    #[test]
    fn resolve_tree_width_config_value_wins() {
        // AC-1: a valid config value (in range) is the effective tree width (config > default).
        let config = Config {
            tree_width: Some(25),
            ..Default::default()
        };
        assert_eq!(resolve(&config, |_| None).tree_width, 25);
    }

    #[test]
    fn resolve_tree_width_defaults_when_absent() {
        // AC-2: omitted -> the built-in default (DEFAULT_TREE_WIDTH = 30).
        let effective = resolve(&Config::default(), |_| None);
        assert_eq!(effective.tree_width, DEFAULT_TREE_WIDTH);
        assert_eq!(effective.tree_width, 30);
    }

    #[test]
    fn resolve_tree_width_clamps_to_range() {
        // AC-3: a value below the floor clamps up to MIN_TREE_WIDTH, above the ceiling clamps down to
        // MAX_TREE_WIDTH — the same range the live resize enforces, so neither column can collapse.
        // Values beyond u16 are accepted (the field is u32) and clamped, not degraded.
        assert_eq!((MIN_TREE_WIDTH, MAX_TREE_WIDTH), (20, 80));
        for (input, want) in [
            (0u32, 20u16),
            (5, 20),
            (19, 20),
            (81, 80),
            (95, 80),
            (u32::MAX, 80),
        ] {
            let cfg = Config {
                tree_width: Some(input),
                ..Default::default()
            };
            assert_eq!(
                resolve(&cfg, |_| None).tree_width,
                want,
                "value {input} must clamp to {want}"
            );
        }
        // The boundary values pass through unchanged.
        for edge in [MIN_TREE_WIDTH, MAX_TREE_WIDTH] {
            let cfg = Config {
                tree_width: Some(edge as u32),
                ..Default::default()
            };
            assert_eq!(resolve(&cfg, |_| None).tree_width, edge);
        }
    }

    #[test]
    fn tree_width_non_representable_degrades_to_default() {
        // AC-4: a non-representable value fails the parse, so the whole config degrades to defaults
        // (Malformed); the resolver then yields the default width (30). AC-4 names both a negative
        // and a string, so cover both — a `u32` field rejects each (an over-large-but-representable
        // value clamps instead — see resolve_tree_width_clamps_to_range).
        // Each fixture also carries a VALID key (`hide_dotfiles = true`) to prove the malformed value
        // defaults the WHOLE config, not just its own field (the valid key is dropped too).
        for src in [
            "tree_width = -1\nhide_dotfiles = true\n",
            "tree_width = \"wide\"\nhide_dotfiles = true\n",
        ] {
            let (config, outcome) = parse_config(src);
            assert_eq!(
                config.tree_width, None,
                "{src:?} must not populate tree_width"
            );
            assert_eq!(
                config.hide_dotfiles, None,
                "{src:?} must default the WHOLE config (the valid hide_dotfiles is dropped too)"
            );
            match outcome {
                LoadOutcome::Malformed(_) => {}
                other => panic!("expected Malformed for {src:?}, got {other:?}"),
            }
            assert_eq!(
                resolve(&config, |_| None).tree_width,
                30,
                "{src:?} → default 30"
            );
        }
    }

    #[test]
    fn resolve_tree_position_config_value_wins() {
        // AC-5: "right" -> Right, "left" -> Left (config > default).
        for (value, want) in [("right", TreePosition::Right), ("left", TreePosition::Left)] {
            let cfg = Config {
                tree_position: Some(value.to_string()),
                ..Default::default()
            };
            assert_eq!(resolve(&cfg, |_| None).tree_position, want);
        }
    }

    #[test]
    fn resolve_tree_position_defaults_when_absent() {
        // AC-6: omitted -> the default side (Left, today's layout).
        assert_eq!(
            resolve(&Config::default(), |_| None).tree_position,
            TreePosition::Left
        );
    }

    #[test]
    fn resolve_tree_position_lenient_and_case_insensitive() {
        // AC-7: an unrecognized value degrades to the default Left without panicking, and a valid
        // value is matched case-insensitively after trimming.
        for (value, want) in [
            ("sideways", TreePosition::Left),
            ("", TreePosition::Left),
            (" RIGHT ", TreePosition::Right),
            ("Left", TreePosition::Left),
            ("RiGhT", TreePosition::Right),
        ] {
            let cfg = Config {
                tree_position: Some(value.to_string()),
                ..Default::default()
            };
            assert_eq!(
                resolve(&cfg, |_| None).tree_position,
                want,
                "{value:?} must resolve to {want:?}"
            );
        }
    }

    #[test]
    fn resolve_open_direction_config_value_wins() {
        // "down" -> Down, "right" -> Right (config > default).
        for (value, want) in [
            ("down", OpenDirection::Down),
            ("right", OpenDirection::Right),
        ] {
            let cfg = Config {
                open_direction: Some(value.to_string()),
                ..Default::default()
            };
            assert_eq!(resolve(&cfg, |_| None).open_direction, want);
        }
    }

    #[test]
    fn resolve_open_direction_defaults_when_absent() {
        // Omitted -> the default side split (Right, today's layout): an installed plugin that
        // never gains a config file must keep opening exactly where it always has.
        assert_eq!(
            resolve(&Config::default(), |_| None).open_direction,
            OpenDirection::Right
        );
    }

    #[test]
    fn resolve_open_direction_lenient_and_accepts_bottom() {
        // Trimmed + case-insensitive like `tree_position`, plus `bottom` as a synonym for herdr's
        // own `down` (the word users reach for). Anything else degrades to Right without panicking.
        for (value, want) in [
            (" DOWN ", OpenDirection::Down),
            ("DoWn", OpenDirection::Down),
            ("bottom", OpenDirection::Down),
            (" Bottom ", OpenDirection::Down),
            ("Right", OpenDirection::Right),
            ("sideways", OpenDirection::Right),
            ("up", OpenDirection::Right),
            ("", OpenDirection::Right),
        ] {
            let cfg = Config {
                open_direction: Some(value.to_string()),
                ..Default::default()
            };
            assert_eq!(
                resolve(&cfg, |_| None).open_direction,
                want,
                "{value:?} must resolve to {want:?}"
            );
        }
    }

    #[test]
    fn open_direction_labels_are_herdr_direction_tokens() {
        // The label is passed STRAIGHT to `herdr ... --direction`, whose only accepted values are
        // `right` and `down` (verified against herdr 0.9.0: `herdr plugin pane open --help` and
        // `herdr pane split --help` each print `[possible values: right, down]`). A label that
        // drifted off that vocabulary would be rejected by the host and the launcher would
        // silently fall back to `right`, so pin both spellings.
        assert_eq!(OpenDirection::Right.label(), "right");
        assert_eq!(OpenDirection::Down.label(), "down");
    }

    #[test]
    fn resolve_tree_max_cols_config_value_wins() {
        // A valid config value (in range) is the effective tree column cap (config > default).
        let cfg = Config {
            tree_max_cols: Some(60),
            ..Default::default()
        };
        assert_eq!(resolve(&cfg, |_| None).tree_max_cols, 60);
    }

    #[test]
    fn resolve_tree_max_cols_defaults_when_absent() {
        // Omitted -> the built-in default (DEFAULT_TREE_MAX_COLS = 30).
        let effective = resolve(&Config::default(), |_| None);
        assert_eq!(effective.tree_max_cols, DEFAULT_TREE_MAX_COLS);
        assert_eq!(effective.tree_max_cols, 30);
    }

    #[test]
    fn resolve_tree_max_cols_clamps_to_range() {
        // Below the floor clamps up (never an unreadable sliver); above the ceiling clamps down (a
        // huge value is the "no cap" escape hatch). Values beyond u16 are accepted (u32 field) and
        // clamped, not degraded.
        assert_eq!((MIN_TREE_MAX_COLS, MAX_TREE_MAX_COLS), (10, 1000));
        for (input, want) in [(0u32, 10u16), (5, 10), (1001, 1000), (u32::MAX, 1000)] {
            let cfg = Config {
                tree_max_cols: Some(input),
                ..Default::default()
            };
            assert_eq!(
                resolve(&cfg, |_| None).tree_max_cols,
                want,
                "value {input} must clamp to {want}"
            );
        }
    }

    #[test]
    fn resolve_preview_max_lines_config_value_wins() {
        // A valid in-range config value is the effective preview line cap (config > default).
        let cfg = Config {
            preview_max_lines: Some(12_000),
            ..Default::default()
        };
        assert_eq!(resolve(&cfg, |_| None).preview_max_lines, 12_000);
    }

    #[test]
    fn resolve_preview_max_lines_defaults_when_absent() {
        let effective = resolve(&Config::default(), |_| None);
        assert_eq!(effective.preview_max_lines, DEFAULT_PREVIEW_MAX_LINES);
        assert_eq!(effective.preview_max_lines, 10000);
    }

    #[test]
    fn resolve_preview_max_lines_clamps_to_range() {
        // Below the floor clamps up (a preview can't shrink to near-nothing); above the ceiling
        // clamps down (a huge cap can't wedge the render pipeline). u32 field so a giant value is
        // clamped, not degraded to default.
        assert_eq!(
            (MIN_PREVIEW_MAX_LINES, MAX_PREVIEW_MAX_LINES),
            (100, 100_000)
        );
        for (input, want) in [
            (0u32, 100u32),
            (99, 100),
            (100_001, 100_000),
            (u32::MAX, 100_000),
        ] {
            let cfg = Config {
                preview_max_lines: Some(input),
                ..Default::default()
            };
            assert_eq!(
                resolve(&cfg, |_| None).preview_max_lines,
                want,
                "value {input} must clamp to {want}"
            );
        }
    }

    #[test]
    fn resolve_preview_max_kib_config_value_wins() {
        let cfg = Config {
            preview_max_kib: Some(4096),
            ..Default::default()
        };
        assert_eq!(resolve(&cfg, |_| None).preview_max_kib, 4096);
    }

    #[test]
    fn resolve_preview_max_kib_defaults_when_absent() {
        let effective = resolve(&Config::default(), |_| None);
        assert_eq!(effective.preview_max_kib, DEFAULT_PREVIEW_MAX_KIB);
        assert_eq!(effective.preview_max_kib, 1024); // 1 MiB
    }

    #[test]
    fn resolve_preview_max_kib_clamps_to_range() {
        // The upper clamp keeps the bounded-read guarantee (AC-N1) at every setting: even the max
        // is a finite read, never "slurp an arbitrary file whole".
        assert_eq!((MIN_PREVIEW_MAX_KIB, MAX_PREVIEW_MAX_KIB), (64, 65_536));
        for (input, want) in [
            (0u32, 64u32),
            (63, 64),
            (65_537, 65_536),
            (u32::MAX, 65_536),
        ] {
            let cfg = Config {
                preview_max_kib: Some(input),
                ..Default::default()
            };
            assert_eq!(
                resolve(&cfg, |_| None).preview_max_kib,
                want,
                "value {input} must clamp to {want}"
            );
        }
    }

    #[test]
    fn preview_caps_converts_kib_to_bytes() {
        // The single conversion point: preview_max_kib × 1024 → Caps.max_bytes; lines pass through.
        let cfg = Config {
            preview_max_lines: Some(3000),
            preview_max_kib: Some(512),
            ..Default::default()
        };
        let caps = resolve(&cfg, |_| None).preview_caps();
        assert_eq!(caps.max_lines, 3000);
        assert_eq!(caps.max_bytes, 512 * 1024);
    }

    #[test]
    fn render_caps_default_matches_config_defaults() {
        // Lockstep guard: render::Caps::default() (used by the width-less/help paths and tests) must
        // equal what a config-absent resolve produces, so a config-less run behaves identically no
        // matter which side computes the caps. If someone changes one default, this fails.
        let from_config = resolve(&Config::default(), |_| None).preview_caps();
        assert_eq!(crate::render::Caps::default(), from_config);
    }

    #[test]
    fn tree_max_cols_non_representable_degrades_to_default() {
        // A non-representable value fails the parse, degrading the whole config to defaults; the
        // resolver then yields the default cap (30).
        // A valid key rides alongside to prove the whole config defaults, not just this field.
        for src in [
            "tree_max_cols = -1\nhide_dotfiles = true\n",
            "tree_max_cols = \"wide\"\nhide_dotfiles = true\n",
        ] {
            let (config, outcome) = parse_config(src);
            assert_eq!(
                config.tree_max_cols, None,
                "{src:?} must not populate the field"
            );
            assert_eq!(
                config.hide_dotfiles, None,
                "{src:?} must default the WHOLE config (valid hide_dotfiles dropped too)"
            );
            match outcome {
                LoadOutcome::Malformed(_) => {}
                other => panic!("expected Malformed for {src:?}, got {other:?}"),
            }
            assert_eq!(
                resolve(&config, |_| None).tree_max_cols,
                30,
                "{src:?} → default 30"
            );
        }
    }

    // --- Settings Applier: effective_editor / effective_renderers
    // (AC-6, AC-7) ---

    /// Mirrors `app::default_renderers()`'s shape (markdown/syntax/diff/full_diff argv), so the
    /// override/derive logic can be tested without reaching into `app.rs`.
    fn test_base_renderers() -> crate::render::Renderers {
        crate::render::Renderers {
            markdown: vec!["glow".to_string(), "-".to_string()],
            diff: vec!["delta".to_string()],
            full_diff: vec!["delta".to_string(), "--line-numbers".to_string()],
            syntax: vec!["bat".to_string(), "-".to_string()],
            timeout: std::time::Duration::from_secs(2),
        }
    }

    #[test]
    fn effective_editor_config_wins_over_platform_default() {
        let eff = EffectiveSettings {
            editor: Some(std::ffi::OsString::from("nano")),
            ..resolve(&Config::default(), |_| None)
        };
        assert_eq!(
            effective_editor(&eff, Some(std::ffi::OsString::from("notepad"))),
            Some(std::ffi::OsString::from("nano"))
        );
    }

    #[test]
    fn effective_editor_falls_back_to_platform_default_when_unset() {
        let eff = resolve(&Config::default(), |_| None);
        assert_eq!(eff.editor, None);
        assert_eq!(
            effective_editor(&eff, Some(std::ffi::OsString::from("notepad"))),
            Some(std::ffi::OsString::from("notepad"))
        );
    }

    #[test]
    fn effective_renderers_markdown_override_leaves_others_at_base() {
        let base = test_base_renderers();
        let eff = EffectiveSettings {
            markdown: Some(vec!["mdcat".to_string()]),
            ..resolve(&Config::default(), |_| None)
        };
        let result = effective_renderers(&eff, &base);
        assert_eq!(result.markdown, vec!["mdcat".to_string()]);
        assert_eq!(result.syntax, base.syntax);
        assert_eq!(result.diff, base.diff);
        assert_eq!(result.timeout, base.timeout);
    }

    #[test]
    fn effective_renderers_full_diff_derives_from_overridden_diff() {
        let base = test_base_renderers();
        let eff = EffectiveSettings {
            diff: Some(vec!["mydiff".to_string(), "-u".to_string()]),
            ..resolve(&Config::default(), |_| None)
        };
        let result = effective_renderers(&eff, &base);
        assert_eq!(
            result.full_diff,
            vec![
                "mydiff".to_string(),
                "-u".to_string(),
                "--line-numbers".to_string()
            ]
        );
    }

    #[test]
    fn effective_renderers_full_diff_stays_at_base_when_diff_not_overridden() {
        let base = test_base_renderers();
        let eff = resolve(&Config::default(), |_| None);
        assert_eq!(eff.diff, None);
        let result = effective_renderers(&eff, &base);
        assert_eq!(result.full_diff, base.full_diff);
        assert_eq!(result.diff, base.diff);
    }
}
