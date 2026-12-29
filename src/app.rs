//! App wiring — assemble the real components and run the terminal event loop.
//!
//! [`run`] is the binary's body: read the herdr launch context, resolve the root and
//! git-presence, build the live Git Service / Content Renderer / Editor Launcher behind the
//! controller's traits, then drive a draw → input → poll loop over a ratatui terminal until
//! the Close intent (AC-20). The terminal is restored on every exit path — including a panic,
//! via the hook `ratatui::try_init` installs.

use crate::controller::{
    Clipboard, Components, ContentProvider, Controller, DiffRenderMode, EditorHandoff,
    EditorOutcome, Effects, GitService, RenderResult, RootProviders, StatusResult,
};
use crate::editor::{EditorLauncher, SpawnError, Spawner};
use crate::git::{self, Baseline, Status};
use crate::presenter::{self, ViewState};
use crate::render::{self, Caps, Prepared, Renderers};
use crate::view_policy::ViewMode;
use crate::{host, input, root};
use crossterm::event::{
    self, DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture, Event,
    KeyEventKind, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::Backend;
use ratatui::{DefaultTerminal, Terminal};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the input poll blocks each tick before draining finished off-thread renders, so
/// late content appears promptly without the loop busy-spinning.
const TICK: Duration = Duration::from_millis(50);
/// The poll interval while a worker owes a result, so it paints soon after it lands instead of up
/// to a full `TICK` later. It also lets a held `j` show the files it passes: at a key-repeat rate
/// faster than `TICK`, every wait would otherwise end in the next key, which supersedes the render
/// that had just finished.
const BUSY_TICK: Duration = Duration::from_millis(10);

/// Per-render wall-clock budget for an external renderer before the plain-text fallback.
const RENDER_TIMEOUT: Duration = Duration::from_secs(5);

/// Wire the components and run the viewer until the user closes it.
///
/// `open_flag` is the CLI `--open` value when present. Combined with
/// [`crate::open_target::OPEN_ENV`] (`FILE_VIEWER_OPEN`, or legacy `HERDR_FILE_VIEWER_OPEN`) as
/// flag > env; an absent/empty pair leaves startup selection unchanged.
pub fn run(open_flag: Option<String>) -> io::Result<()> {
    // Before anything can move the cwd (`follow_root`): external tools keep running from here.
    crate::proc::remember_launch_dir();
    let ctx = host::from_env();
    let resolved = root::resolve(&ctx);

    // Load + resolve the plugin's optional TOML config once, up front (AC-3..AC-5, AC-14, AC-16,
    // AC-17): `eff` is the fully-resolved config > env > default settings the rest of `run` wires
    // in below. Kept alive (borrowed, never moved wholesale) so the Settings section below
    // can read `eff`/`load_outcome` for the in-app Settings display. With no config file present,
    // `load_config_with_path_from_env` returns `Config::default()`, so default behavior is unchanged.
    let (cfg, load_outcome, config_path) = crate::config::load_config_with_path_from_env();
    let eff = crate::config::resolve(&cfg, |k| std::env::var(k).ok());

    // The effective renderers (config overrides layered onto the built-in defaults, AC-7) — built
    // once and reused for both renderer sites below (the root-bound factory's `LiveContent` and
    // `Components`), so a config override is honored identically wherever the renderers are used.
    let renderers = crate::config::effective_renderers(&eff, &default_renderers());

    // The Content Renderer size caps (config `preview_max_lines` / `preview_max_kib`, already clamped
    // and byte-converted). `Copy`, so the factory closure below captures it by value.
    let caps = eff.preview_caps();

    // The root-bound providers are built by a factory so a later re-root rebuilds them against
    // the new root (ADR-0004). Non-capturing — it reads the passed `Resolved`, so re-root gets
    // the new root's git/renderer rather than closing over the launch root.
    let factory_renderers = renderers.clone();
    let providers: Box<dyn Fn(&root::Resolved) -> RootProviders> =
        Box::new(move |resolved: &root::Resolved| {
            let git: Arc<dyn GitService> = Arc::new(LiveGit {
                // In a non-repo there is no repo_root; git is never queried then, but a path is
                // still required, so fall back to the tree root.
                repo_root: resolved
                    .repo_root
                    .clone()
                    .unwrap_or_else(|| resolved.root.clone()),
                base_hint: resolved.base_branch.clone(),
            });
            let content: Box<dyn ContentProvider> = Box::new(LiveContent {
                root: resolved.root.clone(),
                renderers: factory_renderers.clone(),
                caps,
            });
            RootProviders { git, content }
        });
    // The effective editor (AC-6): config > `$EDITOR` (already encoded in `eff.editor`) >
    // platform default (`resolve_editor(None)` — e.g. Notepad on Windows).
    let platform_editor = resolve_editor(None);
    let editor: Box<dyn EditorHandoff> = Box::new(LiveEditor {
        editor: crate::config::effective_editor(&eff, platform_editor.clone()),
    });
    let clipboard: Box<dyn Clipboard> = Box::new(Osc52Clipboard);

    // Seed the changed-file view policy during construction so the first render is dispatched in
    // its final mode (the single worker cannot cancel a job it has already started). The helper
    // resolves the configured-or-context-smart baseline and passes that exact value to Controller.
    let mut controller = startup_controller(
        resolved,
        &eff,
        Components {
            providers,
            editor,
            clipboard,
            renderers: Some(renderers),
        },
    );
    // Wired values for the Settings display (AC-1..AC-4): built from the same controller startup
    // result as the live components, so `?` reports the baseline actually in effect.
    let settings_wired = settings_wired(
        &eff,
        controller.baseline(),
        current_os_kind(),
        platform_editor,
    );
    // Launch has read git by now, so the first frame has its markers. Later refreshes must not
    // freeze input for as long as git takes on a large repository.
    controller.set_background_refresh(true);
    // Apply the config-driven startup hide-dotfiles default (AC-9). The interactive `.` toggle
    // still flips it later.
    controller.apply_hide_dotfiles(eff.hide_dotfiles);
    // Apply the config-driven startup show-ignored default (issue #119): seed the tree exactly
    // as if `i` had already been pressed once. The interactive `i` toggle still flips it later.
    controller.apply_show_ignored(eff.show_ignored);
    // Apply the config-driven tree shape (`compact_dirs`): fold a chain of single-child
    // directories into one row. A startup setting — there is no runtime toggle for it.
    controller.apply_compact_dirs(eff.compact_dirs);
    // Apply the config-driven `expand_changed`: open the folders holding uncommitted changes now,
    // and those of each newly changed file as refreshes land.
    controller.apply_expand_changed(eff.expand_changed);
    // Apply the config-driven `changed_only`: start on the changed-only tree, exactly as if `c`
    // had already been pressed. Inert outside a git repo. Before the open target, so its reveal
    // sees the same filters a live session would.
    controller.apply_changed_only(eff.changed_only);
    // Apply the config-driven quit guard (`confirm_discard`): whether quitting with
    // session annotations held confirms first or discards them immediately.
    controller.apply_confirm_discard(eff.confirm_discard);
    // Apply the config-driven mouse-wheel scroll step (`scroll_lines`); already clamped to >= 1 by
    // the resolver, so the wheel always advances at least one line/item.
    controller.apply_scroll_lines(eff.scroll_lines);
    // Apply the config-driven startup layout: the tree/content split ratio (`tree_width`, already
    // clamped to the split range) and the tree side (`tree_position`). The live grow/shrink keys and
    // divider drag still adjust the split within the session.
    controller.apply_tree_width(eff.tree_width);
    controller.apply_tree_position(eff.tree_position);
    controller.apply_tree_max_cols(eff.tree_max_cols);
    // Launch open target (GH #109): CLI `--open` wins over `FILE_VIEWER_OPEN` (with legacy
    // `HERDR_FILE_VIEWER_OPEN` fallback). Applied after layout/config wiring so reveal + render
    // see the same filters as a live session. Soft-fails with an action notice; never aborts startup.
    let open_env = crate::open_target::open_env_with(|k| std::env::var(k).ok());
    let root = controller.root().to_path_buf();
    let names_a_file =
        |raw: &str| crate::open_target::resolve_under_root(&root, raw).is_some_and(|p| p.is_file());
    if let Some(raw) = crate::open_target::pick_raw_open(open_flag.as_deref(), open_env.as_deref())
        && let Some(target) =
            crate::open_target::parse_open_target_preferring_file(&raw, names_a_file)
    {
        controller.apply_open_target(&target);
    }
    // Format the Settings section body for the `?` overlay (AC-15, AC-18): reflects the load
    // outcome plus every effective setting, so a user can see what's actually in effect, and the
    // resolved config-file location so they know what to fix or create.
    controller.set_settings_display(&eff, &load_outcome, &config_path, &settings_wired);
    // Resolve the effective key bindings from the registry + the config's `[keys]` table:
    // `config > default`, defensively (a rejected entry reverts to its default key set). This
    // is read-only wiring (AC-23): it only reads the already-loaded `cfg` and builds in-memory
    // state, never touching the filesystem or git. The run loop's key arm below decodes against
    // these instead of the hardwired default map; the `KeyLoadOutcome` is stored for the
    // Keybindings overlay to surface any ignored entries (AC-16).
    let (bindings, key_outcome) =
        crate::input::resolve_bindings(crate::input::registry(), cfg.keys.as_ref());
    controller.set_keybindings(bindings, key_outcome);
    // Format the Keybindings section body for the `?` overlay (AC-16, AC-19, AC-20): reads the
    // effective bindings + load outcome just stored above, so the live overlay ships a "Keybindings"
    // tab listing every action's effective key(s), marking custom bindings, and surfacing any
    // ignored `[keys]` entries. Pure/read-only (AC-23).
    controller.set_keybindings_display();
    // Start the complete once-daily remote-notice coordinator off the UI thread. Pass the
    // resolved config > env > default decision once: disabled startup returns its empty sentinel
    // without source or cache work, while enabled startup returns the initial snapshot and one
    // refresh receiver.
    let update_check_enabled = eff.update_check;
    if update_check_enabled && let Some(dir) = crate::update::cache::cache_dir() {
        controller.set_spotlight_dismissal_store(Box::new(
            crate::update::dismissal::FileSpotlightDismissalStore::with_legacy_fallback(
                dir,
                crate::update::cache::legacy_cache_dir(),
            ),
        ));
    }
    controller.set_update(crate::update::start_default_with(!update_check_enabled));
    // Wire the active multiplexer host (herdr or Rex) only when its environment signals it owns
    // this pane. Leaving host unset in a standalone terminal prevents pressing `Z` or `W` outside
    // herdr from talking to an unrelated background herdr server.
    attach_host_with(
        &mut controller,
        ctx.workspace_id.clone(),
        |k| std::env::var(k).ok(),
        || Box::new(crate::herdr::LiveHerdr::from_env()),
        || Box::new(crate::rex::LiveRex::from_env()),
    );
    // Inject the live OS opener for the `O` / `R` hand-offs (AC-13). Non-blocking: unlike the
    // editor hand-off it does NOT suspend the TUI; the opener runs with stdio redirected to null
    // so it cannot draw onto our screen. `with_overrides` layers the config's `open`/`reveal`
    // command overrides on top of the per-OS defaults (AC-8).
    let to_argv =
        |v: Option<Vec<String>>| v.map(|xs| xs.into_iter().map(OsString::from).collect::<Vec<_>>());
    controller.set_opener(Box::new(
        crate::opener::CommandOpener::new(current_os_kind(), Box::new(OpenerSpawner))
            .with_overrides(to_argv(eff.open.clone()), to_argv(eff.reveal.clone())),
    ));

    let mut terminal = ratatui::try_init()?;
    // Mouse is additive to the keyboard-first design (AC-18): herdr forwards mouse events to a
    // pane that requests capture, while reserving Shift+mouse for the terminal's own
    // selection/copy. Best-effort so a terminal without mouse support still runs.
    let _ = execute!(io::stdout(), EnableMouseCapture);
    // Request focus-change reporting so the viewer can refresh git state when it regains focus
    // (herdr forwards FocusGained/FocusLost to a pane that opts in). Best-effort.
    let _ = execute!(io::stdout(), EnableFocusChange);
    // ratatui's panic hook restores the terminal but doesn't know we enabled mouse capture, so
    // chain a disable in front of it — otherwise a panic would leave the host terminal stuck in
    // mouse-reporting mode.
    let prev_hook = std::panic::take_hook();
    restore_terminal_on_ui_panic(Box::new(move |info| {
        let _ = execute!(io::stdout(), DisableMouseCapture);
        let _ = execute!(io::stdout(), DisableFocusChange);
        prev_hook(info);
    }));
    let loop_outcome = event_loop(&mut terminal, &mut controller);
    let outcome = finish_session(&mut controller, loop_outcome);
    let _ = execute!(io::stdout(), DisableMouseCapture);
    let _ = execute!(io::stdout(), DisableFocusChange);
    ratatui::try_restore()?;
    outcome
}

/// Teardown hook applied to every event-loop outcome (normal exit or terminal I/O error):
/// guarantees any active host pane zoom is released before restoring the terminal.
pub(crate) fn finish_session(
    controller: &mut Controller,
    outcome: io::Result<()>,
) -> io::Result<()> {
    controller.leave_host_zoom();
    outcome
}

/// Wire the active host adapter onto `controller` according to `env_get`. Split from `run` so
/// startup host dispatch (Herdr vs Rex vs Standalone, and exact session/block ID wiring) is
/// directly unit-testable without booting a real terminal or spawning host binaries.
pub(crate) fn attach_host_with(
    controller: &mut Controller,
    workspace_id: Option<String>,
    env_get: impl Fn(&str) -> Option<String>,
    make_herdr: impl FnOnce() -> Box<dyn crate::herdr::HerdrCli>,
    make_rex: impl FnOnce() -> Box<dyn crate::rex::RexCli>,
) -> crate::rex::DetectedHost {
    let host = crate::rex::detect_host(&env_get);
    match host {
        crate::rex::DetectedHost::Herdr => {
            controller.set_host(make_herdr(), workspace_id);
        }
        crate::rex::DetectedHost::Rex => {
            controller.set_rex_host(
                make_rex(),
                env_get(crate::rex::SESSION_ENV),
                env_get(crate::rex::BLOCK_ENV),
            );
        }
        crate::rex::DetectedHost::Standalone => {}
    }
    host
}

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync>;

/// Install `restore` as the panic hook for the calling (UI) thread only.
///
/// The hook is process-wide and runs before unwinding, so it also fires for a worker panic that
/// `catch_unwind` goes on to contain. Restoring then would drop raw mode and the alternate screen
/// under a viewer that is still running.
fn restore_terminal_on_ui_panic(restore: PanicHook) {
    let ui = std::thread::current().id();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == ui {
            restore(info);
        }
    }));
}

/// Keep the process cwd on the tree root, re-syncing after a worktree switch re-roots the
/// session. herdr reports each pane's live process cwd in `pane list`, so this is how the
/// root-aware tab launcher (`launch::launch_decision_tab`) learns which root a running viewer
/// shows without any extra host API. Children must not inherit this cwd or resolve binaries from
/// it (it may be an untrusted repository): every external tool is built through
/// [`crate::proc::command`], which resolves bare names from absolute `PATH` entries only, anchors
/// relative program paths to the launch directory, and pins the child cwd to the launch directory
/// (or a stricter private temp directory in `update::gateway`).
/// Best-effort: a failed `chdir` (or an unavailable launch directory, e.g. deleted before startup)
/// only makes the launcher open a fresh viewer instead of switching. Skipping `chdir` when no
/// launch directory was recorded ensures children can never inherit an untrusted viewed repo cwd.
fn follow_root(root: &Path, last: &mut PathBuf) {
    follow_root_if_anchored(root, last, crate::proc::has_launch_dir(), |dir| {
        let _ = std::env::set_current_dir(dir);
    });
}

fn follow_root_if_anchored(
    root: &Path,
    last: &mut PathBuf,
    has_launch_dir: bool,
    chdir: impl FnOnce(&Path),
) {
    if has_launch_dir && root != last.as_path() {
        chdir(root);
        *last = root.to_path_buf();
    }
}

/// Route annotation-modal raw keys before configurable global decoding. Returning `Some` means
/// the modal consumed ownership even when the particular key is an inert no-op, so no printable or
/// fixed modal key can leak to a global quit/editor/copy action.
fn route_annotation_key(
    controller: &mut Controller,
    key: crossterm::event::KeyEvent,
) -> Option<Effects> {
    if controller.annotation_list().is_some() {
        Some(controller.handle_annotations_key(key))
    } else if controller.annotation_editor().is_some() {
        Some(controller.handle_annotation_editor_key(key))
    } else if controller.discard_confirm_open() {
        Some(controller.handle_discard_confirm_key(key))
    } else {
        None
    }
}

/// Maximum gap between repaints while coalescing a burst of queued mouse-wheel events (~20 fps).
const WHEEL_COALESCE_MAX_GAP: Duration = Duration::from_millis(50);

fn is_wheel_event(ev: &Event) -> bool {
    matches!(
        ev,
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight,
            ..
        })
    )
}

/// Decide whether to defer a dirty redraw before reading the next input event.
///
/// Only defers when the previous event was a mouse wheel, elapsed time since the last draw is
/// within [`WHEEL_COALESCE_MAX_GAP`], and another **wheel** event is already queued. If a
/// non-wheel event (click, drag, key, resize, focus) is queued next, it is stashed in
/// `pending_event` and this returns `false` so the deferred frame paints FIRST — keeping mouse
/// hit-testing against live geometry.
fn defer_draw_for_queued_wheel(
    dirty: bool,
    last_was_wheel: bool,
    since_last_draw: Duration,
    pending_event: &mut Option<Event>,
    mut poll_ready: impl FnMut() -> io::Result<bool>,
    mut read_next: impl FnMut() -> io::Result<Event>,
) -> io::Result<bool> {
    if !dirty
        || !last_was_wheel
        || since_last_draw >= WHEEL_COALESCE_MAX_GAP
        || pending_event.is_some()
    {
        return Ok(false);
    }
    if !poll_ready()? {
        return Ok(false);
    }
    let next = read_next()?;
    let defer = is_wheel_event(&next);
    *pending_event = Some(next);
    Ok(defer)
}

/// Reconcile terminal dimensions even while idle, painting only when state or size changed.
/// Returns `true` when a frame was drawn. The generic backend keeps missed-resize recovery
/// hermetically testable.
fn draw_if_needed<B: Backend>(
    terminal: &mut Terminal<B>,
    controller: &mut Controller,
    dirty: &mut bool,
) -> Result<bool, B::Error> {
    // A split may resize after our first size query but before crossterm's first poll installs
    // its SIGWINCH listener. No input then makes the frame dirty, so draw's autoresize would
    // never run. Query only the backend size each tick (no tree walk or unconditional repaint).
    *dirty |= terminal.size()? != terminal.get_frame().area().as_size();
    if *dirty {
        let mut need_redraw = false;
        terminal.draw(|frame| {
            let view: ViewState = controller.view_state();
            let viewports = presenter::draw(frame, &view);
            // Feed the drawn content viewport back so content scrolling can be clamped to
            // it on the next intent, and the hit-test geometry so a mouse event maps to the
            // live layout. `true` means a deferred launch-open zoom armed, a post-draw clamp
            // adjusted an offset, or hiding a pin shifted focus — paint again so the screen
            // reflects the updated state.
            need_redraw =
                controller.set_drawn_frame(viewports, presenter::geometry(frame.area(), &view));
        })?;
        *dirty = need_redraw;
        return Ok(true);
    }
    Ok(false)
}

/// Fold one input [`Effects`] into the frame.
///
/// Clear runs first (`terminal.clear()` is best-effort, then `dirty` is forced on).
/// Key arms pass `stop_on_quit`: a quit effect returns before redraw is folded, and the
/// caller leaves the loop. The mouse arm passes `false` so only that clear and redraw
/// half runs; mouse input never quits.
fn apply_input_effects<B: Backend>(
    terminal: &mut Terminal<B>,
    dirty: &mut bool,
    fx: Effects,
    stop_on_quit: bool,
) -> bool {
    if fx.clear {
        let _ = terminal.clear();
        *dirty = true;
    }
    if stop_on_quit && fx.quit {
        return true;
    }
    *dirty |= fx.redraw;
    false
}

struct EventLoopState {
    dirty: bool,
    last_draw: Instant,
    last_was_wheel: bool,
    pending_event: Option<Event>,
}

impl EventLoopState {
    fn new(now: Instant) -> Self {
        Self {
            dirty: true, // paint the first frame
            last_draw: now,
            last_was_wheel: false,
            pending_event: None,
        }
    }
}

/// Run one iteration of the event loop. Returns `Ok(true)` when the user requested quit.
/// Generic over backend, clock, and event source so tests can exercise wheel coalescing and
/// `pending_event` hand-off directly against a `TestBackend`.
fn run_event_loop_step<B: Backend>(
    terminal: &mut Terminal<B>,
    controller: &mut Controller,
    state: &mut EventLoopState,
    mut clock: impl FnMut() -> Instant,
    mut poll_event: impl FnMut(Duration) -> io::Result<bool>,
    mut read_event: impl FnMut() -> io::Result<Event>,
) -> io::Result<bool>
where
    B::Error: std::fmt::Display,
{
    let deferring = defer_draw_for_queued_wheel(
        state.dirty,
        state.last_was_wheel,
        clock().saturating_duration_since(state.last_draw),
        &mut state.pending_event,
        || poll_event(Duration::ZERO),
        &mut read_event,
    )?;
    if !deferring
        && draw_if_needed(terminal, controller, &mut state.dirty)
            .map_err(|e| io::Error::other(e.to_string()))?
    {
        // Stamp AFTER the draw finishes so a slow frame (>= WHEEL_COALESCE_MAX_GAP) does not
        // consume its own coalescing budget before the next queued wheel event is checked.
        state.last_draw = clock();
    }

    let next_event = if let Some(ev) = state.pending_event.take() {
        Some(ev)
    } else {
        let tick = if state.dirty {
            // `draw_if_needed` asked for an immediate follow-up paint (e.g. post-draw scroll
            // clamp or deferred launch zoom); poll non-blockingly so it paints right away.
            Duration::ZERO
        } else if controller.awaiting_worker() {
            BUSY_TICK
        } else {
            TICK
        };
        if poll_event(tick)? {
            Some(read_event()?)
        } else {
            None
        }
    };

    state.last_was_wheel = false;
    if let Some(ev) = next_event {
        state.last_was_wheel = is_wheel_event(&ev);
        match ev {
            // Project-content search owns all raw keys while open: printable characters edit the
            // query instead of firing global actions, and Enter/Esc confirm or cancel.
            Event::Key(key)
                if key.kind == KeyEventKind::Press && controller.project_search_open() =>
            {
                let fx = controller.handle_project_search_key(key);
                if apply_input_effects(terminal, &mut state.dirty, fx, true) {
                    return Ok(true);
                }
            }
            // While the finder overlay is open, every key press is routed directly to
            // `handle_finder_key` so printable keys (including `j`, `w`, `q`, …) edit the
            // query instead of firing viewer intents (AC-7). The arm is gated on
            // `finder_open()` so it is entirely skipped when the finder is closed, leaving
            // the existing `input::decode` arm below to run unchanged.
            Event::Key(key) if key.kind == KeyEventKind::Press && controller.finder_open() => {
                let fx = controller.handle_finder_key(key);
                if apply_input_effects(terminal, &mut state.dirty, fx, true) {
                    return Ok(true); // finder never quits; harmless for symmetry
                }
            }
            // While a bottom prompt is open (go-to-line `:` or in-file search `/`,
            // `PromptMode::Search`), route every key press to handle_prompt_key so
            // digits/printables edit the prompt instead of firing viewer intents (AC-21).
            // Mutually exclusive with the finder arm above — only one modal is ever open.
            Event::Key(key) if key.kind == KeyEventKind::Press && controller.prompt_open() => {
                let fx = controller.handle_prompt_key(key);
                if apply_input_effects(terminal, &mut state.dirty, fx, true) {
                    return Ok(true);
                }
            }
            // While the help overlay is open, every key press is routed directly to
            // `handle_help_key` so printable keys (including `j`, `q`, …) navigate the
            // overlay instead of firing viewer intents (AC-20). Mutually exclusive with the
            // finder/prompt arms above — only one modal is ever open.
            Event::Key(key) if key.kind == KeyEventKind::Press && controller.help_open() => {
                let fx = controller.handle_help_key(key);
                if apply_input_effects(terminal, &mut state.dirty, fx, true) {
                    return Ok(true);
                }
            }
            // While line-select mode is active, route every key press to
            // `handle_line_select_key` so `j`/`k`/arrows (and their Shift-extend forms) move
            // the marker instead of firing viewer intents. Mutually exclusive with the
            // finder/prompt/help arms above — only one modal is ever open.
            Event::Key(key)
                if key.kind == KeyEventKind::Press && controller.line_select_active() =>
            {
                let fx = controller.handle_line_select_key(key);
                if apply_input_effects(terminal, &mut state.dirty, fx, true) {
                    return Ok(true);
                }
            }
            // Annotation overview/editor keys are fixed modal controls/raw text. Route them
            // before global decoding so `q`, `e`, `d`, `D`, `y`, and remapped printables cannot
            // trigger viewer actions beneath the modal.
            Event::Key(key)
                if key.kind == KeyEventKind::Press && controller.annotation_raw_keys_owned() =>
            {
                let fx = route_annotation_key(controller, key)
                    .expect("an open annotation modal has a raw-key route");
                if apply_input_effects(terminal, &mut state.dirty, fx, true) {
                    return Ok(true);
                }
            }
            Event::Key(key)
                if key.kind == KeyEventKind::Press
                    && let Some(intent) = input::decode(key, controller.bindings()) =>
            {
                let fx = controller.handle(intent);
                // When `fx.clear` is set (an external program, the editor, drew over the
                // screen), `apply_input_effects` forces a full repaint: `terminal.clear()`
                // resets ratatui's back buffer so the next draw rewrites every cell (a
                // plain redraw would only diff against the stale buffer and skip cells).
                // `clear()` first issues a cursor-position (DSR) query to preserve the
                // cursor; a real interactive terminal answers it, so this succeeds and the
                // repaint is full. It is best-effort because a terminal that never
                // answers (e.g. a headless/test pty) must not crash the viewer. There the
                // repaint is skipped and the pane may stay stale until the next change,
                // which is strictly better than aborting (constitution: the loop never
                // crashes).
                // The e2e editor test exercises exactly this failure path.
                if apply_input_effects(terminal, &mut state.dirty, fx, true) {
                    return Ok(true);
                }
            }
            // Mouse input (capture is enabled in `run`): clicks select / activate, the
            // wheel scrolls, dragging the divider resizes. It never quits the viewer.
            Event::Mouse(me) => {
                let fx = controller.handle_mouse(me);
                apply_input_effects(terminal, &mut state.dirty, fx, false);
            }
            // The pane regained focus (herdr forwards focus events to a pane that opts in):
            // re-read git state so external changes — a merge, pull, or commit in another
            // pane — show in the tree without a relaunch. FocusLost needs no action.
            Event::FocusGained => state.dirty |= controller.handle_focus_gained().redraw,
            Event::FocusLost => {}
            // The pane was resized: redraw so the two-column layout and content reflow to
            // the new geometry. `terminal.draw` autoresizes its buffers before drawing, so
            // marking the frame dirty is enough.
            Event::Resize(_, _) => state.dirty = true,
            _ => {}
        }
    }
    // A render finished by the worker becomes visible on the next draw (AC-23).
    if let Some(fx) = controller.poll() {
        state.dirty |= fx.redraw;
    }
    // Advance the self-expiring status flash; it redraws once per phase change (dim / gone),
    // never on every idle tick, so a quiet screen stays quiet after it fades.
    let tick_now = clock();
    if controller.tick_flash(tick_now) {
        state.dirty = true;
    }
    // Launch open-range passive highlight (1s); redraw once when it expires.
    if controller.tick_open_range_flash(tick_now) {
        state.dirty = true;
    }
    Ok(false)
}

/// Draw (only when something changed), read one input (or time out), drain renders; repeat
/// until the Close intent. Drawing only when `dirty` avoids rebuilding every visible
/// tree row in `view_state` on every idle tick. Backend size reconciliation also catches
/// a startup resize whose notification arrived before input polling was initialized.
fn event_loop(terminal: &mut DefaultTerminal, controller: &mut Controller) -> io::Result<()> {
    let mut cwd_root = PathBuf::new();
    let mut state = EventLoopState::new(Instant::now());
    loop {
        follow_root(controller.root(), &mut cwd_root);
        if run_event_loop_step(
            terminal,
            controller,
            &mut state,
            Instant::now,
            event::poll,
            event::read,
        )? {
            return Ok(());
        }
    }
}

/// The live Git Service: read-only queries against the resolved repository (AC-7/9/16).
struct LiveGit {
    repo_root: PathBuf,
    base_hint: Option<String>,
}

impl GitService for LiveGit {
    fn status(&self) -> BTreeMap<PathBuf, Status> {
        git::status(&self.repo_root)
    }
    fn changed_set(&self, baseline: Baseline) -> BTreeMap<PathBuf, Status> {
        git::changed_set(&self.repo_root, baseline, self.base_hint.as_deref())
    }
    fn refresh(&self, baseline: Baseline) -> StatusResult {
        self.refresh_unless(baseline, &|| false).unwrap_or_default()
    }
    fn refresh_unless(
        &self,
        baseline: Baseline,
        give_up: &dyn Fn() -> bool,
    ) -> Option<StatusResult> {
        git::refresh_unless(
            &self.repo_root,
            baseline,
            self.base_hint.as_deref(),
            give_up,
        )
    }
    fn diff(&self, rel_path: &Path, baseline: Baseline, full_context: bool) -> String {
        git::diff(
            &self.repo_root,
            rel_path,
            baseline,
            self.base_hint.as_deref(),
            full_context,
        )
    }
    fn diff_unless(
        &self,
        rel_path: &Path,
        baseline: Baseline,
        full_context: bool,
        superseded: &dyn Fn() -> bool,
    ) -> Option<String> {
        git::diff_unless(
            &self.repo_root,
            rel_path,
            baseline,
            self.base_hint.as_deref(),
            full_context,
            superseded,
        )
    }
    fn diff_directory(&self, rel_dir: &Path, baseline: Baseline) -> String {
        git::diff_directory(
            &self.repo_root,
            rel_dir,
            baseline,
            self.base_hint.as_deref(),
        )
    }
    fn diff_directory_unless(
        &self,
        rel_dir: &Path,
        baseline: Baseline,
        superseded: &dyn Fn() -> bool,
    ) -> Option<String> {
        git::diff_directory_unless(
            &self.repo_root,
            rel_dir,
            baseline,
            self.base_hint.as_deref(),
            superseded,
        )
    }
    fn head_unless(&self, give_up: &dyn Fn() -> bool) -> Option<(Option<String>, Option<String>)> {
        git::head_state_unless(&self.repo_root, give_up)
    }
}

/// Whether a configured renderer command invokes Delta directly. Custom tools and shell
/// wrappers are left untouched by Delta-specific presentation flags.
fn is_delta_renderer(command: &[String]) -> bool {
    command
        .first()
        .and_then(|program| Path::new(program).file_stem())
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("delta"))
}

/// Add a Delta option before a possible stdin `-` positional argument, without duplicating an
/// equivalent short or long flag. Keeping options before `-` preserves the command shape used by
/// configured stdin renderers.
fn add_delta_option(
    command: &[String],
    flag: &str,
    value: Option<&str>,
    short: Option<&str>,
) -> Vec<String> {
    let mut out = command.to_vec();
    if out
        .iter()
        .any(|arg| arg == flag || short.is_some_and(|short| arg == short))
    {
        return out;
    }
    let insert_at = out.iter().rposition(|arg| arg == "-").unwrap_or(out.len());
    out.insert(insert_at, flag.to_string());
    if let Some(value) = value {
        out.insert(insert_at + 1, value.to_string());
    }
    out
}

/// Build the side-by-side command for a configured renderer. Only Delta understands these flags;
/// a custom renderer is returned unchanged rather than being passed unsupported arguments.
fn side_by_side_renderer(command: &[String]) -> Vec<String> {
    if !is_delta_renderer(command) {
        return command.to_vec();
    }
    let command = add_delta_option(command, "--side-by-side", None, Some("-s"));
    add_delta_option(&command, "--wrap-right-percent", Some("1"), None)
}

/// The live Content Renderer: classify + delegate to the external renderers, with guards.
struct LiveContent {
    root: PathBuf,
    renderers: Renderers,
    /// The size caps (line + byte) for classifying/previewing content, resolved from config
    /// (`preview_max_lines` / `preview_max_kib`) at startup. `Copy`.
    caps: Caps,
}

impl ContentProvider for LiveContent {
    fn render(&self, path: &Path, mode: ViewMode, raw_diff: Option<&str>) -> RenderResult {
        // The width-less entry point: no pane width known, so glow keeps its `-w 0` (no wrap).
        self.render_at_width(path, mode, raw_diff, None, None, DiffRenderMode::default())
    }

    fn render_at_width(
        &self,
        path: &Path,
        mode: ViewMode,
        raw_diff: Option<&str>,
        width: Option<u16>,
        pane_width: Option<u16>,
        diff_render_mode: DiffRenderMode,
    ) -> RenderResult {
        // Both diff modes render from git's diff text, not the file bytes — so a deleted or
        // binary file still shows its diff (AC-9), and there is no point classifying (a wasted
        // bounded file read). Other modes classify first (binary / size guards, AC-12/13).
        // `Prepared::Binary` is inert for the diff path inside `render`.
        let prepared = if matches!(mode, ViewMode::Diff | ViewMode::FullDiff) {
            Prepared::Binary
        } else {
            render::classify(&self.root, path, self.caps)
        };
        let name = path.file_name().and_then(OsStr::to_str);
        // Retain the raw source lines behind a source-mapped render: `SyntaxContent` displays one
        // rendered line per source line, so the copy paths can hand back the file's own text
        // (byte-faithful — real tabs, no `bat` gutter/tab-expansion) and anchor the gutter width
        // exactly. Transformed views (markdown / diffs) have no per-display-line source → `None`.
        let source = match (&mode, &prepared) {
            (ViewMode::SyntaxContent, Prepared::Full { text })
            | (ViewMode::SyntaxContent, Prepared::Truncated { text, .. }) => {
                Some(text.lines().map(str::to_owned).collect())
            }
            _ => None,
        };
        // For rendered markdown at a known pane width, point glow's `-w` at that width so it lays
        // out and wraps tables to fit the pane (columns sized, cells ellipsized, borders intact),
        // and pads every line to exactly that width — the Presenter's re-wrap is then a no-op
        // rather than shattering a natural-width `-w 0` table across the border rows. The bundled
        // markdown style has `margin: 0`, so glow's output lines are exactly `width` wide.
        // `bat` and custom diff tools manage their own width; they use the configured commands
        // unchanged. Delta is spawned with stdout piped (not a real tty), so it cannot auto-detect
        // the pane width and gets an explicit `-w`/`--width` when the pane has been measured.
        // Select the configured delegate for the current diff presentation. Side-by-side flags
        // are added only for Delta commands and are never duplicated; custom diff commands remain
        // valid but keep their own presentation. Raw mode bypasses external commands below.
        let base_renderers = if matches!(mode, ViewMode::Diff | ViewMode::FullDiff) {
            match diff_render_mode {
                DiffRenderMode::Delta => self.renderers.clone(),
                DiffRenderMode::DeltaSideBySide => Renderers {
                    diff: side_by_side_renderer(&self.renderers.diff),
                    full_diff: side_by_side_renderer(&self.renderers.full_diff),
                    ..self.renderers.clone()
                },
                DiffRenderMode::Raw => self.renderers.clone(),
            }
        } else {
            self.renderers.clone()
        };
        let (content, notice) = if matches!(mode, ViewMode::Diff | ViewMode::FullDiff)
            && diff_render_mode == DiffRenderMode::Raw
        {
            render::render_raw_diff(raw_diff, self.caps)
        } else {
            match (
                mode,
                width.filter(|w| *w > 0),
                pane_width.filter(|w| *w > 0),
            ) {
                (ViewMode::RenderedMarkdown, Some(w), _) => {
                    let wrapped = Renderers {
                        markdown: render::with_wrap_width(&base_renderers.markdown, w),
                        ..base_renderers.clone()
                    };
                    render::render(&wrapped, &prepared, mode, raw_diff, name, self.caps)
                }
                (ViewMode::Diff | ViewMode::FullDiff, _, Some(w)) => {
                    // Delta is piped rather than attached to a terminal, so pass the drawable
                    // pane width explicitly. Custom diff commands are left untouched.
                    let wrapped = Renderers {
                        diff: if is_delta_renderer(&base_renderers.diff) {
                            render::with_wrap_width(&base_renderers.diff, w)
                        } else {
                            base_renderers.diff.clone()
                        },
                        full_diff: if is_delta_renderer(&base_renderers.full_diff) {
                            render::with_wrap_width(&base_renderers.full_diff, w)
                        } else {
                            base_renderers.full_diff.clone()
                        },
                        ..base_renderers.clone()
                    };
                    render::render(&wrapped, &prepared, mode, raw_diff, name, self.caps)
                }
                _ => render::render(&base_renderers, &prepared, mode, raw_diff, name, self.caps),
            }
        };
        RenderResult {
            content,
            notices: notice.into_iter().collect(),
            source,
        }
    }
}

/// Resolve the editor command to use, given `$EDITOR`'s raw value (AC-8 part).
///
/// unix: unchanged (AC-3) — a set `$EDITOR` is used as-is; unset stays `None` (the editor
/// hand-off then reports "no editor configured", today's behaviour). Windows: a set `$EDITOR`
/// is likewise used as-is; unset falls back to a known default (`notepad.exe`, always present
/// on Windows) instead of leaving the hand-off unconfigured.
#[cfg(not(windows))]
fn resolve_editor(editor: Option<OsString>) -> Option<OsString> {
    editor
}

#[cfg(windows)]
fn resolve_editor(editor: Option<OsString>) -> Option<OsString> {
    editor.or_else(|| {
        // Default to Notepad, resolved to its ABSOLUTE `System32` path. A bare `notepad.exe`
        // would be subject to Windows' executable search order — which can include the process
        // working directory, here an *untrusted* browsed repo — so a `notepad.exe` planted in the
        // repo could be spawned instead of the system editor, breaking the read-only/no-repo-code
        // boundary (constitution #1). Resolving via `%SystemRoot%` closes that hole. If
        // `SystemRoot` is somehow unset, fall back to no editor (a "no editor configured" notice)
        // rather than a hijackable bare name.
        let root = std::env::var_os("SystemRoot").filter(|r| !r.is_empty())?;
        let mut p = std::path::PathBuf::from(root);
        p.push("System32");
        p.push("notepad.exe");
        Some(p.into_os_string())
    })
}

/// The live Editor Launcher: spawn `$EDITOR <file>` as a blocking hand-off, suspending and
/// restoring the TUI around it. A missing `$EDITOR` is a non-fatal error the controller
/// surfaces as a notice.
struct LiveEditor {
    editor: Option<OsString>,
}

impl EditorHandoff for LiveEditor {
    fn open(&mut self, file: &Path) -> EditorOutcome {
        let Some(editor) = self.editor.clone() else {
            // No terminal change yet, so nothing to restore.
            return EditorOutcome::NotLaunched("no editor configured (set $EDITOR)".into());
        };
        // Once we touch the terminal we must always try to restore it, even if suspending or
        // the editor itself fails — otherwise the viewer would keep running with raw mode off
        // or outside the alternate screen.
        let suspended = suspend_tui();
        let launched = if suspended.is_ok() {
            EditorLauncher::new(editor).open(file, &mut ProcessSpawner)
        } else {
            // Don't run the editor over a half-suspended terminal.
            Ok(())
        };
        let resumed = resume_tui();
        // Report the first failure in order: suspend, then the editor, then restore.
        let suspend_err = suspended.err();
        let launched_err = launched.err();
        let resume_err = resumed.err();
        if let Some(e) = suspend_err {
            return EditorOutcome::NotLaunched(e.to_string());
        }
        if let Some(e) = launched_err {
            // Distinguish a launch failure from a successful launch that exited non-zero:
            // only NotLaunched is reported as "could not open editor".
            return match e {
                SpawnError::NotLaunched(e) => EditorOutcome::NotLaunched(e.to_string()),
                SpawnError::NonZeroExit(detail) => EditorOutcome::NonZeroExit(detail),
            };
        }
        if let Some(_e) = resume_err {
            // The editor launched and ran (we are past the launch-error check), then drawing
            // it over the screen left the terminal in editor mode and the restore failed. The
            // editor DID take over and may have changed the file, so this is a takeover, not a
            // launch failure: returning `TookOver` makes the controller refresh git state +
            // re-render (the file may differ) and forces the run loop's full repaint, which is
            // also the recovery for the failed restore. Reporting it as `NotLaunched` would both
            // skip that refresh (stale markers/content after a real edit) and show a misleading
            // "Could not open editor" notice for an editor that did open.
            return EditorOutcome::TookOver;
        }
        // The editor drew over the screen → the run loop forces a full repaint.
        EditorOutcome::TookOver
    }
}

/// The live Clipboard: copy via the OSC 52 terminal escape sequence. This is the portable,
/// dependency-free way for a TUI in a pane to set the *host* terminal's clipboard — it travels
/// through terminal multiplexers (herdr, tmux with passthrough) and SSH, unlike a native
/// clipboard API bound to the local display. The sequence produces no visible output, so
/// writing it mid-loop never disturbs the ratatui screen.
struct Osc52Clipboard;

impl Clipboard for Osc52Clipboard {
    fn copy(&mut self, text: &str) -> io::Result<()> {
        // OSC 52: ESC ] 52 ; c ; <base64 payload> BEL — `c` selects the clipboard. The payload is
        // a path, which can include an untrusted, attacker-chosen file name (trust boundary #1).
        // base64-encoding it confines the bytes to `[A-Za-z0-9+/=]`, so a name containing ESC/BEL
        // or another OSC sequence cannot break out of this one and drive the terminal — the same
        // defense-in-depth the renderer path applies to file content.
        let seq = format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()));
        let mut out = io::stdout();
        out.write_all(seq.as_bytes())?;
        out.flush()
    }
}

/// Standard base64 (RFC 4648) — a few lines so OSC 52 needs no extra dependency, matching the
/// project's minimal-deps style. OSC 52 payloads are base64; the terminal decodes them.
fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18 & 0x3f) as usize] as char);
        out.push(ALPHABET[(n >> 12 & 0x3f) as usize] as char);
        // Pad the final partial group with '=' (one byte → "xx==", two bytes → "xxx=").
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6 & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Runs the editor command and waits for it (the hand-off is synchronous, as for a terminal
/// editor like vim).
struct ProcessSpawner;

impl Spawner for ProcessSpawner {
    fn spawn(&mut self, argv: &[OsString]) -> Result<(), SpawnError> {
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| SpawnError::NotLaunched(io::Error::other("empty editor command")))?;
        // A failed `Command::status` (e.g. the binary is not on PATH) is a launch failure —
        // the editor never ran. Map it through `NotLaunched` so the controller words the
        // notice as "could not open editor" rather than as an editor exit.
        let status = crate::proc::command(prog)
            .args(args)
            .status()
            .map_err(SpawnError::NotLaunched)?;
        if status.success() {
            Ok(())
        } else {
            // The editor launched and ran; only its exit code is non-zero. Reported separately
            // so the controller says "editor exited with …", not "could not open editor".
            Err(SpawnError::NonZeroExit(format!("{status}")))
        }
    }

    fn spawn_raw_arg(&mut self, _program: &OsStr, _raw_arg: &OsStr) -> Result<(), SpawnError> {
        Err(SpawnError::NotLaunched(io::Error::new(
            io::ErrorKind::Unsupported,
            "raw-arg spawn is only supported by the OS opener",
        )))
    }
}

/// Spawns the OS opener **fire-and-forget**: the child is launched with stdio redirected to null
/// (so a chatty opener like `xdg-open` printing a warning cannot draw onto the live TUI) and the
/// **event loop is never blocked** — pressing `O`/`R` returns immediately and cannot freeze the
/// viewer even if an opener is slow or hangs (AC-6, non-blocking). `open`/`xdg-open`/`explorer`
/// are short-lived launchers that dispatch to the GUI app and exit on their own. A launch failure
/// (e.g. the opener binary is missing) is reported as `NotLaunched` (AC-7); a post-launch exit code
/// is intentionally NOT observed (that is what fire-and-forget means), unlike the blocking editor
/// hand-off's `ProcessSpawner`, which waits and can surface a `NonZeroExit`.
///
/// The launched child is **reaped on a throwaway thread** (`std::thread` — the same off-thread
/// idiom the renderer uses) rather than by dropping its handle: on unix, dropping a `Child`
/// without waiting leaves the exited launcher as a **zombie** until the viewer itself exits, so a
/// long session with many `O`/`R` presses would accumulate defunct processes (constitution §5,
/// good plugin citizen). `wait()` runs off the input thread, so this stays non-blocking.
fn spawn_opener_command(cmd: &mut Command) -> Result<(), SpawnError> {
    // `spawn` (not `status`): launch and return immediately, never blocking the event loop.
    let mut child = crate::proc::in_launch_dir(cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(SpawnError::NotLaunched)?;
    // Reap the short-lived launcher off the input thread so it doesn't linger as a zombie.
    // The thread ends as soon as the child exits (~immediately); its status is discarded
    // (fire-and-forget). A failed reaper thread-spawn is non-fatal — worst case is the same
    // zombie we accept today, never a blocked or crashed viewer.
    let _ = std::thread::Builder::new()
        .name("opener-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

#[cfg(windows)]
fn opener_raw_command(program: &OsStr, raw_arg: &OsStr) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = crate::proc::command(program);
    cmd.raw_arg(raw_arg);
    cmd
}

struct OpenerSpawner;
impl Spawner for OpenerSpawner {
    fn spawn(&mut self, argv: &[OsString]) -> Result<(), SpawnError> {
        let (prog, args) = argv
            .split_first()
            .ok_or_else(|| SpawnError::NotLaunched(io::Error::other("empty opener command")))?;
        let mut cmd = crate::proc::command(prog);
        cmd.args(args);
        spawn_opener_command(&mut cmd)
    }

    fn spawn_raw_arg(&mut self, program: &OsStr, raw_arg: &OsStr) -> Result<(), SpawnError> {
        #[cfg(windows)]
        {
            let mut cmd = opener_raw_command(program, raw_arg);
            spawn_opener_command(&mut cmd)
        }
        #[cfg(not(windows))]
        {
            let _ = (program, raw_arg);
            Err(SpawnError::NotLaunched(io::Error::new(
                io::ErrorKind::Unsupported,
                "Windows raw-arg spawn is only supported on Windows",
            )))
        }
    }
}

/// Map the compile-time build target to the [`OsKind`](crate::opener::OsKind) whose opener
/// convention to build for. `xdg-open` is the freedesktop default on non-mac/non-windows unixes.
fn current_os_kind() -> crate::opener::OsKind {
    if cfg!(target_os = "macos") {
        crate::opener::OsKind::Mac
    } else if cfg!(target_os = "windows") {
        crate::opener::OsKind::Windows
    } else {
        crate::opener::OsKind::Linux
    }
}

/// Leave raw mode + the alternate screen so an external editor owns a clean terminal. Mouse
/// capture is dropped too: otherwise our capture mode leaks into the editor, which would see
/// raw mouse escape sequences instead of normal input.
fn suspend_tui() -> io::Result<()> {
    let _ = execute!(io::stdout(), DisableMouseCapture);
    let _ = execute!(io::stdout(), DisableFocusChange);
    disable_raw_mode()?;
    execute!(io::stdout(), LeaveAlternateScreen)
}

/// Choose the baseline for a fresh controller. An absent or invalid config value arrives as
/// `None`, so the existing root-aware default remains authoritative.
fn initial_baseline(default: impl FnOnce() -> Baseline, configured: Option<Baseline>) -> Baseline {
    configured.unwrap_or_else(default)
}

/// Build the initial controller from the resolved root and settings. Keeping this seam pure over
/// its injected components makes the config-to-controller startup handoff directly testable.
fn startup_controller(
    resolved: root::Resolved,
    eff: &crate::config::EffectiveSettings,
    components: Components,
) -> Controller {
    let baseline = initial_baseline(|| git::default_baseline(&resolved), eff.baseline);
    let mut controller = Controller::new_with_changed_file_view(
        resolved,
        baseline,
        components,
        eff.changed_file_view,
    );
    controller.apply_double_click_file(eff.double_click_file);
    controller
}

/// Re-enter raw mode + the alternate screen after the editor returns, and re-arm mouse capture
/// for the viewer (best-effort, matching `run`'s setup).
fn resume_tui() -> io::Result<()> {
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen)?;
    let _ = execute!(io::stdout(), EnableMouseCapture);
    let _ = execute!(io::stdout(), EnableFocusChange);
    Ok(())
}

/// Resolve glow's `-s` style argument: the bundled palette style if it ships in the
/// executable's own install tree (prose in the host ANSI palette, stripped `##` markers,
/// syntax-highlighted code blocks), else glow's built-in `dark` so markdown still renders
/// rather than failing on a missing `-s` file.
///
/// The style is a glow *argument* — trusted, operator-configured — so it is located ONLY
/// relative to the executable, **never the cwd**: the viewed repo is untrusted and could
/// otherwise plant an `assets/markdown-style.json` for the cwd fallback to pick up, turning
/// repo content into the (trusted) renderer's config.
/// Bundled WCAG AA markdown palette embedded at compile time so standalone installs (e.g.
/// `~/.local/bin/file-viewer` used from Rex without a plugin checkout) still render glow
/// with the exact bundled theme instead of falling back to glow's default.
const EMBEDDED_MARKDOWN_STYLE: &str = include_str!("../assets/markdown-style.json");

fn markdown_style() -> String {
    markdown_style_with(
        std::env::current_exe().ok().as_deref(),
        crate::update::cache::cache_dir().as_deref(),
    )
}

fn markdown_style_with(exe: Option<&Path>, cache_dir: Option<&Path>) -> String {
    bundled_style_path(exe)
        .or_else(|| embedded_style_path(cache_dir))
        .unwrap_or_else(|| "dark".to_string())
}

/// Materialize [`EMBEDDED_MARKDOWN_STYLE`] into `<cache_dir>/markdown-style.json` (only rewriting
/// if absent or stale) so standalone installs can pass a real file path to `glow -s`. Never reads
/// or writes inside the viewed repository.
fn embedded_style_path(cache_dir: Option<&Path>) -> Option<String> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let dir = cache_dir?;
    if !dir.is_absolute() {
        return None;
    }
    let target = dir.join("markdown-style.json");
    let target_str = target.to_str()?.to_owned();
    let up_to_date = std::fs::read_to_string(&target)
        .map(|existing| existing == EMBEDDED_MARKDOWN_STYLE)
        .unwrap_or(false);
    if !up_to_date {
        std::fs::create_dir_all(dir).ok()?;
        let pid = std::process::id();
        let mut created = None;
        for _ in 0..16 {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = dir.join(format!(".markdown-style.{pid}.{seq}.tmp"));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
            {
                Ok(f) => {
                    created = Some((tmp, f));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        let (tmp, mut file) = created?;
        if file.write_all(EMBEDDED_MARKDOWN_STYLE.as_bytes()).is_err() {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
        drop(file);
        if std::fs::rename(&tmp, &target).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
    }
    Some(target_str)
}

/// Find `assets/markdown-style.json` among the ancestors of the executable — the trusted
/// install dir (the binary runs from `<root>/target/<profile>/file-viewer`, with the
/// asset at `<root>/assets/…`, under both `herdr plugin link` and `plugin install`). Pure
/// over its input, so it is unit-testable and provably never consults the cwd. `None` (→
/// caller uses `dark`) when `exe` is absent or no ancestor bundles the asset.
fn bundled_style_path(exe: Option<&Path>) -> Option<String> {
    exe?.ancestors()
        .map(|anc| anc.join("assets/markdown-style.json"))
        .find(|candidate| candidate.is_file())
        .map(|candidate| candidate.to_string_lossy().into_owned())
}

/// Build the [`crate::help::SettingsWired`] the Settings display reads, from the same startup
/// resolution the live components use. Extracted from `run` (which needs a terminal) so the wiring
/// itself is testable: the `open`/`reveal` labels must not be crossed, and the editor must follow
/// config > `$EDITOR` > platform default.
fn settings_wired(
    eff: &crate::config::EffectiveSettings,
    baseline: Baseline,
    os: crate::opener::OsKind,
    platform_editor: Option<std::ffi::OsString>,
) -> crate::help::SettingsWired {
    crate::help::SettingsWired {
        editor: crate::config::effective_editor(eff, platform_editor),
        open: crate::opener::default_opener_display(os, crate::opener::OpenAction::Open),
        reveal: crate::opener::default_opener_display(os, crate::opener::OpenAction::Reveal),
        baseline,
    }
}

/// The default external renderers (the documented runtime deps). Each reads the untrusted
/// content on **stdin** (never as an argument); a missing one degrades to plain text +
/// notice (AC-24/25). `{name}` is substituted with the sanitized file name for language
/// detection.
fn default_renderers() -> Renderers {
    Renderers {
        // glow's default `auto` style downgrades to the plain "notty" renderer when stdout is a
        // pipe (the viewer always captures it), leaving `#`, `**`, etc. literal — so a concrete
        // style is forced (the bundled palette style, else `dark`) and color is forced on the
        // subprocess (see `render::renderer_command`). `-w 0` disables glow's own wrapping/
        // line-padding: otherwise it pads every line to 80 cols, and in a narrower pane that
        // trailing padding wraps to a blank row after each line ("gaps"); the Presenter's own
        // wrap reflows to the actual pane width instead.
        markdown: vec![
            "glow".into(),
            "-s".into(),
            markdown_style(),
            "-w".into(),
            "0".into(),
            "-".into(),
        ],
        // delta already colorizes piped output (its default), and has no `--color=always` flag.
        diff: vec!["delta".into()],
        // The full-file diff view adds delta's line-number gutter, so the whole file is shown
        // with its line numbers and the diff inline (the compact `diff` omits the gutter).
        full_diff: vec!["delta".into(), "--line-numbers".into()],
        syntax: vec![
            "bat".into(),
            "--color=always".into(),
            // `numbers` shows a line-number gutter (still shown when piped, given --color).
            "--style=numbers".into(),
            "--paging=never".into(),
            "--file-name={name}".into(),
            "-".into(),
        ],
        timeout: RENDER_TIMEOUT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follow_root_refuses_to_chdir_without_recorded_launch_dir() {
        let mut last = PathBuf::new();
        let mut chdir_targets = Vec::new();
        follow_root_if_anchored(Path::new("/untrusted/repo"), &mut last, false, |p| {
            chdir_targets.push(p.to_path_buf());
        });
        assert!(
            chdir_targets.is_empty(),
            "must not chdir into an untrusted repo when launch_dir is unavailable"
        );
        assert!(last.as_os_str().is_empty());

        follow_root_if_anchored(Path::new("/untrusted/repo"), &mut last, true, |p| {
            chdir_targets.push(p.to_path_buf());
        });
        assert_eq!(chdir_targets, vec![PathBuf::from("/untrusted/repo")]);
        assert_eq!(last, PathBuf::from("/untrusted/repo"));
    }

    const PANIC_FIXTURE_ENV: &str = "HERDR_FV_PANIC_HOOK_FIXTURE";

    /// The panic hook is process-wide, so its effect is observed in a child process running only
    /// the fixture below.
    #[test]
    fn a_contained_worker_panic_leaves_the_terminal_alone_and_a_ui_panic_restores_it() {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "app::tests::panic_hook_fixture", "--nocapture"])
            .env(PANIC_FIXTURE_ENV, "1")
            .output()
            .expect("the fixture process runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("restores: worker=0 ui=1"),
            "{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn panic_hook_fixture() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        if std::env::var_os(PANIC_FIXTURE_ENV).is_none() {
            return;
        }
        static RESTORES: AtomicUsize = AtomicUsize::new(0);
        restore_terminal_on_ui_panic(Box::new(|_| {
            RESTORES.fetch_add(1, Ordering::SeqCst);
        }));
        std::thread::spawn(|| std::panic::catch_unwind(|| panic!("worker")).is_err())
            .join()
            .expect("the worker contains its panic");
        let worker = RESTORES.swap(0, Ordering::SeqCst);
        let _ = std::panic::catch_unwind(|| panic!("ui"));
        println!(
            "restores: worker={worker} ui={}",
            RESTORES.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn missed_resize_notification_repaints_idle_layout_without_any_input() {
        use ratatui::backend::TestBackend;
        use ratatui::layout::Rect;

        for (initial, resized) in [
            ((133, 73), (131, 71)), // split's outer size -> actual inner size (host borders)
            ((200, 24), (82, 20)),  // narrower/shorter
            ((82, 20), (200, 24)),  // wider/taller
            ((80, 24), (80, 36)),   // height-only change
        ] {
            let (mut controller, root) = route_controller("missed-startup-resize");
            let mut terminal = Terminal::new(TestBackend::new(initial.0, initial.1)).unwrap();
            let mut dirty = true;
            draw_if_needed(&mut terminal, &mut controller, &mut dirty).unwrap();
            assert!(!dirty, "the initial frame has no deferred zoom");

            // Force the startup race clock-free: the backend changes AFTER the first draw, but
            // no Event::Resize, focus event, worker result, or key marks the app dirty.
            terminal.backend_mut().resize(resized.0, resized.1);
            draw_if_needed(&mut terminal, &mut controller, &mut dirty).unwrap();
            assert_eq!(
                terminal.get_frame().area(),
                Rect::new(0, 0, resized.0, resized.1),
                "an idle tick must reconcile the actual terminal dimensions"
            );
            assert!(!dirty);

            // Compare the COMPLETE rendered screen, including root header and bottom-right
            // '? help', against a fresh frame at the final geometry, not just a dirty flag.
            let view = controller.view_state();
            let mut expected = Terminal::new(TestBackend::new(resized.0, resized.1)).unwrap();
            expected
                .draw(|frame| {
                    presenter::draw(frame, &view);
                })
                .unwrap();
            assert_eq!(terminal.backend().buffer(), expected.backend().buffer());
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    /// The controller tells a resize from a scrollbar only by what the loop feeds back to it.
    #[test]
    fn a_frame_feeds_back_the_pane_and_the_pinned_text_area() {
        use crate::intent::Intent;
        use ratatui::backend::TestBackend;

        const LINES: usize = 60;
        struct Long;
        impl ContentProvider for Long {
            fn render(&self, path: &Path, _: ViewMode, _: Option<&str>) -> RenderResult {
                RenderResult {
                    content: ratatui::text::Text::raw(format!(
                        "{}{}",
                        path.display(),
                        "\nx".repeat(LINES - 1)
                    )),
                    notices: Vec::new(),
                    source: None,
                }
            }
        }
        let settle = |terminal: &mut Terminal<TestBackend>, controller: &mut Controller| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut dirty = true;
            while dirty || controller.awaiting_worker() {
                draw_if_needed(terminal, controller, &mut dirty).unwrap();
                dirty |= controller.poll().is_some();
                assert!(Instant::now() < deadline, "the frame never settles");
                std::thread::sleep(Duration::from_millis(1));
            }
        };

        let root = tmp("frame-feedback");
        for name in ["a.md", "b.md"] {
            std::fs::write(root.join(name), "x").unwrap();
        }
        let mut controller = Controller::new(
            root::Resolved {
                root: root.clone(),
                is_git_repo: false,
                repo_root: None,
                is_worktree: false,
                base_branch: None,
            },
            Baseline::Head,
            Components {
                providers: Box::new(|_| RootProviders {
                    git: Arc::new(RouteGit),
                    content: Box::new(Long),
                }),
                editor: Box::new(RouteEditor),
                clipboard: Box::new(RouteClipboard),
                renderers: None,
            },
        );
        let mut terminal = Terminal::new(TestBackend::new(200, 24)).unwrap();
        settle(&mut terminal, &mut controller);

        let renders = controller.render_seq();
        controller.handle(Intent::NavDown);
        settle(&mut terminal, &mut controller);
        assert_eq!(
            controller.render_seq() - renders,
            1,
            "its scrollbar came back, but that is no resize"
        );

        // The pin starts with the size of the pane it was made in.
        controller.pin_active_preview();
        terminal.backend_mut().resize(200, 30);
        settle(&mut terminal, &mut controller);
        for _ in 0..3 {
            if controller.view_state().focus != presenter::Focus::Pinned {
                controller.handle(Intent::ToggleFocus);
            }
        }
        for _ in 0..10 {
            controller.handle(Intent::PageDown);
        }
        settle(&mut terminal, &mut controller);
        let pinned = controller.view_state().pinned.expect("the pin is shown");
        let text_rows = terminal.backend().buffer().area.height - 2;
        assert_eq!(usize::from(pinned.scroll + text_rows), LINES);

        // Too narrow for both: the pin that had focus is hidden, and the next frame has to show that.
        terminal.backend_mut().resize(100, 30);
        let mut dirty = false;
        draw_if_needed(&mut terminal, &mut controller, &mut dirty).unwrap();
        assert_eq!(controller.view_state().focus, presenter::Focus::Content);
        assert!(dirty);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unchanged_terminal_size_does_not_redraw_an_idle_frame() {
        use ratatui::backend::TestBackend;

        let (mut controller, root) = route_controller("idle-size-check");
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        let mut dirty = true;
        draw_if_needed(&mut terminal, &mut controller, &mut dirty).unwrap();
        assert!(!dirty);
        let frame_count = terminal.get_frame().count();
        let render_seq = controller.render_seq();

        for _ in 0..5 {
            draw_if_needed(&mut terminal, &mut controller, &mut dirty).unwrap();
        }
        assert_eq!(
            terminal.get_frame().count(),
            frame_count,
            "stable idle ticks must not draw or rebuild view_state"
        );
        assert_eq!(
            controller.render_seq(),
            render_seq,
            "size polling must not dispatch renders"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wheel_coalescing_defers_queued_wheels_and_flushes_before_non_wheel_or_budget() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton};

        let wheel = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 50,
            row: 10,
            modifiers: KeyModifiers::NONE,
        });
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 50,
            row: 10,
            modifiers: KeyModifiers::NONE,
        });
        let key = Event::Key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));

        // Queued follow-up wheel within budget defers drawing and stashes the event.
        let mut pending = None;
        let defer = defer_draw_for_queued_wheel(
            true,
            true,
            Duration::from_millis(10),
            &mut pending,
            || Ok(true),
            || Ok(wheel.clone()),
        )
        .unwrap();
        assert!(
            defer,
            "queued wheel within gap must defer intermediate draw"
        );
        assert_eq!(pending, Some(wheel.clone()));

        // A queued click or key must NOT defer: the stashed event waits until after the draw so
        // hit-test geometry matches the scrolled frame.
        for non_wheel in [click, key] {
            let mut pending = None;
            let defer = defer_draw_for_queued_wheel(
                true,
                true,
                Duration::from_millis(10),
                &mut pending,
                || Ok(true),
                || Ok(non_wheel.clone()),
            )
            .unwrap();
            assert!(!defer, "non-wheel event must flush deferred draw first");
            assert_eq!(pending, Some(non_wheel));
        }

        // Reaching WHEEL_COALESCE_MAX_GAP forces a draw even with more wheel events queued.
        let mut pending = None;
        let mut polled = false;
        let defer = defer_draw_for_queued_wheel(
            true,
            true,
            WHEEL_COALESCE_MAX_GAP,
            &mut pending,
            || {
                polled = true;
                Ok(true)
            },
            || Ok(wheel.clone()),
        )
        .unwrap();
        assert!(!defer, "elapsed budget must paint to avoid starvation");
        assert!(!polled && pending.is_none());

        // No queued input or non-wheel prior event draws immediately.
        let mut pending = None;
        assert!(
            !defer_draw_for_queued_wheel(
                true,
                true,
                Duration::from_millis(1),
                &mut pending,
                || Ok(false),
                || unreachable!("no event polled"),
            )
            .unwrap()
        );
        assert!(
            !defer_draw_for_queued_wheel(
                true,
                false,
                Duration::from_millis(1),
                &mut pending,
                || Ok(true),
                || unreachable!("prior event was not a wheel"),
            )
            .unwrap()
        );
    }

    #[test]
    fn post_draw_viewport_clamp_repaints_the_clamped_bottom_frame() {
        use ratatui::backend::TestBackend;

        let root = tmp("clamp-repaint");
        std::fs::write(root.join("a.txt"), "seed\n").unwrap();
        struct FiftyLines;
        impl ContentProvider for FiftyLines {
            fn render(&self, _: &Path, _: ViewMode, _: Option<&str>) -> RenderResult {
                let text = (0..50)
                    .map(|i| format!("ROW-{i:02}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                RenderResult {
                    content: ratatui::text::Text::raw(text),
                    notices: Vec::new(),
                    source: None,
                }
            }
        }
        let components = Components {
            providers: Box::new(|_| RootProviders {
                git: Arc::new(RouteGit),
                content: Box::new(FiftyLines),
            }),
            editor: Box::new(RouteEditor),
            clipboard: Box::new(RouteClipboard),
            renderers: None,
        };
        let mut controller = Controller::new(
            root::Resolved {
                root: root.clone(),
                is_git_repo: false,
                repo_root: None,
                is_worktree: false,
                base_branch: None,
            },
            Baseline::Head,
            components,
        );
        // Drain the initial async render so the 50-line body is loaded.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !controller
            .view_state()
            .active
            .content
            .lines
            .first()
            .is_some_and(|l| l.to_string().contains("ROW-00"))
        {
            assert!(Instant::now() < deadline, "render timed out");
            let _ = controller.poll();
            std::thread::sleep(Duration::from_millis(2));
        }

        let mut terminal = Terminal::new(TestBackend::new(100, 14)).unwrap();
        let mut dirty = true;
        assert!(draw_if_needed(&mut terminal, &mut controller, &mut dirty).unwrap());
        assert!(!dirty);

        // Scroll to the bottom of the 14-row terminal.
        controller.active_interaction_mut().vertical_scroll = u16::MAX;
        let _ = controller.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 60,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
        dirty = true;
        assert!(draw_if_needed(&mut terminal, &mut controller, &mut dirty).unwrap());
        let old_bottom = controller.content_scroll();
        assert!(old_bottom > 0);

        // Grow the terminal taller: the first draw paints at `old_bottom` and then viewport
        // feedback clamps `vertical_scroll` smaller, so `dirty` MUST remain true for an
        // immediate follow-up paint of the clamped view.
        terminal.backend_mut().resize(100, 24);
        assert!(draw_if_needed(&mut terminal, &mut controller, &mut dirty).unwrap());
        assert!(
            controller.content_scroll() < old_bottom,
            "growing the pane must clamp the bottom scroll smaller"
        );
        assert!(
            dirty,
            "a post-draw clamp must keep dirty set so the stale frame is repainted"
        );
        assert!(draw_if_needed(&mut terminal, &mut controller, &mut dirty).unwrap());
        assert!(!dirty, "the clamped frame settles without looping");

        let view = controller.view_state();
        let mut expected = Terminal::new(TestBackend::new(100, 24)).unwrap();
        expected
            .draw(|frame| {
                presenter::draw(frame, &view);
            })
            .unwrap();
        assert_eq!(terminal.backend().buffer(), expected.backend().buffer());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn event_loop_step_coalesces_wheel_burst_and_delivers_queued_key_after_paint() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::backend::TestBackend;
        use std::collections::VecDeque;

        let root = tmp("loop-coalesce");
        std::fs::write(root.join("a.txt"), "seed\n").unwrap();
        struct HundredLines;
        impl ContentProvider for HundredLines {
            fn render(&self, _: &Path, _: ViewMode, _: Option<&str>) -> RenderResult {
                let text = (0..100)
                    .map(|i| format!("LINE-{i:03}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                RenderResult {
                    content: ratatui::text::Text::raw(text),
                    notices: Vec::new(),
                    source: None,
                }
            }
        }
        let components = Components {
            providers: Box::new(|_| RootProviders {
                git: Arc::new(RouteGit),
                content: Box::new(HundredLines),
            }),
            editor: Box::new(RouteEditor),
            clipboard: Box::new(RouteClipboard),
            renderers: None,
        };
        let mut controller = Controller::new(
            root::Resolved {
                root: root.clone(),
                is_git_repo: false,
                repo_root: None,
                is_worktree: false,
                base_branch: None,
            },
            Baseline::Head,
            components,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !controller
            .view_state()
            .active
            .content
            .lines
            .first()
            .is_some_and(|l| l.to_string().contains("LINE-000"))
        {
            assert!(Instant::now() < deadline, "render timed out");
            let _ = controller.poll();
            std::thread::sleep(Duration::from_millis(2));
        }

        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        let t0 = Instant::now();
        let mut state = EventLoopState::new(t0);

        // Initial paint populates geometry so content-pane wheel events hit-test into Content.
        // Simulate a slow initial paint (80 ms > WHEEL_COALESCE_MAX_GAP): `last_draw` must be
        // stamped AFTER the draw finishes so the queued wheel burst right after still coalesces.
        let queue = std::cell::RefCell::new(VecDeque::new());
        let mut init_calls = 0usize;
        assert!(
            !run_event_loop_step(
                &mut terminal,
                &mut controller,
                &mut state,
                || {
                    init_calls += 1;
                    if init_calls == 1 {
                        t0
                    } else {
                        t0 + Duration::from_millis(80)
                    }
                },
                |_| Ok(!queue.borrow().is_empty()),
                || Ok(queue.borrow_mut().pop_front().unwrap()),
            )
            .unwrap()
        );
        assert_eq!(
            state.last_draw,
            t0 + Duration::from_millis(80),
            "last_draw must record post-draw completion time, not pre-draw time"
        );
        let draws_after_init = terminal.get_frame().count();
        assert_eq!(controller.content_scroll(), 0);

        // Queue 5 wheel-downs followed immediately by `q` (quit) inside the 50ms coalesce gap
        // following the slow draw.
        let wheel_down = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 60,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        for _ in 0..5 {
            queue.borrow_mut().push_back(wheel_down.clone());
        }
        queue.borrow_mut().push_back(Event::Key(KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
        )));

        let mut now = t0 + Duration::from_millis(85);
        let mut quit_seen = false;
        let mut draws_before_quit = 0;
        for _ in 0..10 {
            let step_now = now;
            let quit = run_event_loop_step(
                &mut terminal,
                &mut controller,
                &mut state,
                || step_now,
                |_| Ok(!queue.borrow().is_empty()),
                || Ok(queue.borrow_mut().pop_front().unwrap()),
            )
            .unwrap();
            now += Duration::from_millis(1);
            if quit {
                quit_seen = true;
                draws_before_quit = terminal.get_frame().count() - draws_after_init;
                break;
            }
        }
        assert!(
            quit_seen,
            "queued non-wheel key behind a wheel burst must not be dropped"
        );
        assert!(
            controller.content_scroll() >= 15,
            "all 5 wheel notches applied (scroll={})",
            controller.content_scroll()
        );
        assert_eq!(
            draws_before_quit, 1,
            "5 queued wheel events within the gap collapse into one draw flushed before `q`"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn initial_baseline_uses_configured_value_or_preserves_the_context_default() {
        assert_eq!(
            initial_baseline(|| Baseline::Base, None),
            Baseline::Base,
            "an absent or invalid config value keeps the feature-branch default"
        );
        assert_eq!(
            initial_baseline(|| Baseline::Head, None),
            Baseline::Head,
            "an absent or invalid config value keeps the default-branch default"
        );
        assert_eq!(
            initial_baseline(|| Baseline::Base, Some(Baseline::Head)),
            Baseline::Head
        );
        assert_eq!(
            initial_baseline(
                || unreachable!("the default asks git, so a configured value must not"),
                Some(Baseline::Base)
            ),
            Baseline::Base
        );
    }

    /// Every git process costs milliseconds at launch or on each focus-gain, so the number is part
    /// of the behaviour: raise one of these only for a question the same step does not already
    /// answer. Each query counts twice, for itself and for the filter inventory that must precede it.
    /// Only this thread's commands count, so the render worker's diff is not in these numbers.
    #[test]
    fn git_processes_per_action_stay_at_the_number_of_distinct_questions() {
        let repo = std::env::temp_dir().join(format!("hfv-git-count-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| {
            let mut command = Command::new("git");
            // A git hook, for one, exports these; the fixture must never write to that repository.
            for var in [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_COMMON_DIR",
                "GIT_INDEX_FILE",
                "GIT_OBJECT_DIRECTORY",
                "GIT_CONFIG",
            ] {
                command.env_remove(var);
            }
            let done = command
                .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(&repo)
                .status()
                .expect("git runs");
            assert!(done.success(), "git {args:?}");
        };
        std::fs::write(repo.join("a.txt"), "1\n").unwrap();
        run(&["init", "-q", "-b", "main"]);
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "one"]);
        run(&["branch", "develop"]);
        std::fs::write(repo.join("b.txt"), "1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "two"]);
        run(&["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo.join("a.txt"), "2\n").unwrap();
        std::fs::write(repo.join("new.txt"), "1\n").unwrap();

        fn counted<T>(action: impl FnOnce() -> T) -> (T, usize) {
            let before = git::commands_built();
            let out = action();
            (out, git::commands_built() - before)
        }
        let ctx = crate::context::LaunchContext {
            cwd: repo.clone(),
            ..Default::default()
        };
        let (resolved, n) = counted(|| root::resolve(&ctx));
        assert_eq!(n, 2, "resolving the root is one question");
        let (baseline, n) = counted(|| git::default_baseline(&resolved));
        assert_eq!((baseline, n), (Baseline::Base, 4), "base branch, HEAD");

        let live = LiveGit {
            repo_root: repo.clone(),
            base_hint: None,
        };
        let ((status, changed), n) = counted(|| live.refresh(Baseline::Head));
        assert_eq!((status.len(), changed.len(), n), (2, 2, 2), "one status");
        let ((status, changed), n) = counted(|| live.refresh(Baseline::Base));
        assert_eq!(
            (status.len(), changed.len(), n),
            (2, 2, 8),
            "status, base branch, merge-base, diff"
        );
        // The trait would answer for a service that cannot give up, and hold up the next preview.
        let ((file, folder), n) = counted(|| {
            (
                live.diff_unless(Path::new("a.txt"), Baseline::Base, false, &|| true),
                live.diff_directory_unless(Path::new(""), Baseline::Base, &|| true),
            )
        });
        assert_eq!((file, folder, n), (None, None, 0), "nobody wants them");
        // The trait would have no answer at all, and a pin would keep the name of the last branch.
        let (head, n) = counted(|| live.head_unless(&|| false));
        assert_eq!((head, n), (Some(git::head_state(&repo)), 2), "one question");
        assert_eq!(live.head_unless(&|| true), None, "nobody waits for it");
        let hinted = LiveGit {
            repo_root: repo.clone(),
            base_hint: Some("develop".to_string()),
        };
        let (_, changed) = hinted.refresh(Baseline::Base);
        assert_eq!(changed.len(), 3, "b.txt is new since the hinted base");

        let components = Components {
            providers: Box::new({
                let repo = repo.clone();
                move |_| RootProviders {
                    git: Arc::new(LiveGit {
                        repo_root: repo.clone(),
                        base_hint: None,
                    }),
                    content: Box::new(RouteContent),
                }
            }),
            editor: Box::new(RouteEditor),
            clipboard: Box::new(RouteClipboard),
            renderers: None,
        };
        let (mut controller, n) = counted(|| Controller::new(resolved, Baseline::Base, components));
        assert_eq!(n, 10, "construction is one refresh plus HEAD");
        assert_eq!(controller.view_state().branch.as_deref(), Some("feature"));
        let (_, n) = counted(|| controller.handle_focus_gained());
        assert_eq!(n, 10, "so is a focus-gain");
        drop(controller);
        let _ = std::fs::remove_dir_all(&repo); // the render worker's last git may still hold it
    }

    #[test]
    fn configured_baseline_reaches_the_initial_controller() {
        for (configured, expected) in [
            (Some(" HEAD "), Baseline::Head),
            (Some("base"), Baseline::Base),
            (Some("unrecognized"), Baseline::Head),
        ] {
            let eff = crate::config::resolve(
                &crate::config::Config {
                    baseline: configured.map(str::to_owned),
                    ..crate::config::Config::default()
                },
                |_| None,
            );
            let (controller, _root) = route_controller_with_settings("startup-baseline", &eff);
            assert_eq!(
                controller.baseline(),
                expected,
                "{configured:?} must flow from config through startup selection into Controller"
            );
        }
    }

    // ---- resolve_editor: default-editor platform seam (AC-8) --------------

    /// A set `$EDITOR` is always used as-is, on every platform.
    #[test]
    fn resolve_editor_passes_through_a_set_value() {
        assert_eq!(
            resolve_editor(Some(OsString::from("vim"))),
            Some(OsString::from("vim"))
        );
    }

    /// unix: an unset `$EDITOR` stays `None` (today's behaviour, unchanged — AC-3).
    #[cfg(not(windows))]
    #[test]
    fn resolve_editor_unix_unset_stays_none() {
        assert_eq!(resolve_editor(None), None);
    }

    /// Windows: an unset `$EDITOR` falls back to an ABSOLUTE `System32\notepad.exe` (never a
    /// bare, search-path-hijackable `notepad.exe` — see the seam's security note). `windows-latest`
    /// always has `%SystemRoot%` set, so the default resolves to a real absolute path.
    #[cfg(windows)]
    #[test]
    fn resolve_editor_windows_unset_falls_back_to_absolute_notepad() {
        let got = resolve_editor(None).expect("a default editor on Windows");
        let p = std::path::Path::new(&got);
        assert!(
            p.is_absolute(),
            "the default editor path is absolute: {got:?}"
        );
        assert!(
            got.to_string_lossy()
                .to_lowercase()
                .ends_with("system32\\notepad.exe"),
            "defaults to System32\\notepad.exe: {got:?}"
        );
    }

    /// A fresh empty temp dir for a test (no tempfile dep — matches the project's hermetic
    /// test style). Distinct per `tag` so parallel unit tests don't collide.
    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hfv-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[derive(Default)]
    struct RouteGit;

    impl GitService for RouteGit {
        fn status(&self) -> BTreeMap<PathBuf, Status> {
            BTreeMap::new()
        }

        fn changed_set(&self, _baseline: Baseline) -> BTreeMap<PathBuf, Status> {
            BTreeMap::new()
        }

        fn diff(&self, _path: &Path, _baseline: Baseline, _full_context: bool) -> String {
            String::new()
        }
        fn diff_directory(&self, _rel_dir: &Path, _baseline: Baseline) -> String {
            String::new()
        }
    }

    struct RouteContent;

    impl ContentProvider for RouteContent {
        fn render(&self, _path: &Path, _mode: ViewMode, _diff: Option<&str>) -> RenderResult {
            RenderResult {
                content: ratatui::text::Text::raw("body"),
                notices: Vec::new(),
                source: None,
            }
        }
    }

    struct RouteEditor;

    impl EditorHandoff for RouteEditor {
        fn open(&mut self, _file: &Path) -> EditorOutcome {
            EditorOutcome::NoTakeover
        }
    }

    struct RouteClipboard;

    impl Clipboard for RouteClipboard {
        fn copy(&mut self, _text: &str) -> io::Result<()> {
            Ok(())
        }
    }

    fn route_controller(tag: &str) -> (Controller, PathBuf) {
        let eff = crate::config::resolve(&crate::config::Config::default(), |_| None);
        route_controller_with_settings(tag, &eff)
    }

    fn route_controller_with_settings(
        tag: &str,
        eff: &crate::config::EffectiveSettings,
    ) -> (Controller, PathBuf) {
        let root = tmp(tag);
        std::fs::write(root.join("note.rs"), "fn main() {}\n").unwrap();
        let resolved = crate::root::Resolved {
            root: root.clone(),
            is_git_repo: false,
            repo_root: None,
            is_worktree: false,
            base_branch: None,
        };
        let controller = startup_controller(
            resolved,
            eff,
            Components {
                providers: Box::new(|_| RootProviders {
                    git: Arc::new(RouteGit),
                    content: Box::new(RouteContent),
                }),
                editor: Box::new(RouteEditor),
                clipboard: Box::new(RouteClipboard),
                renderers: None,
            },
        );
        (controller, root)
    }

    /// The short tick must end with the work it waits for. Each state here either owes a result or
    /// looks as if it might: a selection that bumps the render sequence without a job, a reflow that
    /// was superseded, a renderer that crashed, a search that was closed.
    #[test]
    fn the_loop_polls_quickly_only_while_a_worker_result_is_due() {
        use crate::intent::Intent;
        use ratatui::backend::TestBackend;
        use std::sync::{Condvar, Mutex};

        #[derive(Clone, Default)]
        struct Gate(Arc<(Mutex<bool>, Condvar)>);
        impl Gate {
            fn set(&self, open: bool) {
                *self.0.0.lock().unwrap() = open;
                self.0.1.notify_all();
            }
            fn pass(&self) {
                let open = self.0.0.lock().unwrap();
                drop(self.0.1.wait_while(open, |open| !*open).unwrap());
            }
        }
        struct GatedRender(Gate);
        impl ContentProvider for GatedRender {
            fn render(&self, path: &Path, _: ViewMode, _: Option<&str>) -> RenderResult {
                self.0.pass();
                assert!(!path.ends_with("crash.rs"), "a renderer that panics");
                RenderResult {
                    content: ratatui::text::Text::raw("body"),
                    notices: Vec::new(),
                    source: None,
                }
            }
        }

        let root = tmp("busy-tick");
        std::fs::create_dir(root.join("a-folder")).unwrap();
        std::fs::write(root.join("crash.rs"), "x").unwrap();
        std::fs::write(root.join("doc.md"), "x").unwrap();
        let gate = Gate::default();
        let provider_gate = gate.clone();
        let mut controller = Controller::new(
            root::Resolved {
                root: root.clone(),
                is_git_repo: false,
                repo_root: None,
                is_worktree: false,
                base_branch: None,
            },
            Baseline::Head,
            Components {
                providers: Box::new(move |_| RootProviders {
                    git: Arc::new(RouteGit),
                    content: Box::new(GatedRender(provider_gate.clone())),
                }),
                editor: Box::new(RouteEditor),
                clipboard: Box::new(RouteClipboard),
                renderers: None,
            },
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        let mut state = EventLoopState::new(Instant::now());
        // How long the loop is prepared to sleep in the controller's current state.
        let mut tick = |controller: &mut Controller| {
            loop {
                let mut waited = Duration::ZERO;
                run_event_loop_step(
                    &mut terminal,
                    controller,
                    &mut state,
                    Instant::now,
                    |wait| {
                        waited = wait;
                        Ok(false)
                    },
                    || unreachable!("no event is ever ready"),
                )
                .unwrap();
                if !waited.is_zero() {
                    return waited; // a zero wait is a follow-up paint, not a sleep
                }
            }
        };
        let settle = |controller: &mut Controller| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while controller.awaiting_worker() {
                controller.poll();
                assert!(Instant::now() < deadline, "the result never landed");
                std::thread::sleep(Duration::from_millis(2));
            }
        };

        assert_eq!((BUSY_TICK.as_millis(), TICK.as_millis()), (10, 50));
        // The first draw sets the pane width. Were it to come after the moves below, it would start
        // a reflow, and that would hide a render that is not waited for.
        assert_eq!(tick(&mut controller), TICK, "a folder is selected");
        controller.handle(Intent::NavDown); // crash.rs
        controller.handle(Intent::NavDown); // doc.md
        assert_eq!(tick(&mut controller), BUSY_TICK, "a render is due");
        gate.set(true);
        settle(&mut controller);
        assert_eq!(tick(&mut controller), TICK, "it landed");

        gate.set(false);
        controller.set_content_viewport(40, 10);
        assert_eq!(tick(&mut controller), BUSY_TICK, "a reflow is due");
        controller.handle(Intent::NavUp);
        controller.handle(Intent::NavUp); // a-folder: a new sequence number, but no job
        assert_eq!(tick(&mut controller), TICK, "nothing is due for a folder");
        gate.set(true);
        controller.handle(Intent::NavDown); // crash.rs
        settle(&mut controller);
        assert_eq!(
            tick(&mut controller),
            TICK,
            "a crashed render has landed too"
        );

        let scan = gate.clone();
        controller.set_project_searcher(Arc::new(move |_, _| {
            scan.pass();
            None
        }));
        gate.set(false);
        controller.handle(Intent::OpenProjectSearch);
        controller.handle_project_search_key(route_key(crossterm::event::KeyCode::Char('x')));
        assert_eq!(tick(&mut controller), BUSY_TICK, "a scan is running");
        controller.handle_project_search_key(route_key(crossterm::event::KeyCode::Esc));
        assert_eq!(
            tick(&mut controller),
            TICK,
            "closing the search ends the wait"
        );
        gate.set(true);
        drop(controller);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn route_key(code: crossterm::event::KeyCode) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }

    #[test]
    fn annotation_editor_raw_printables_route_before_global_decoding() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (mut controller, root) = route_controller("app-route-editor");
        controller.handle(crate::intent::Intent::AddAnnotation);
        assert!(controller.annotation_editor().is_some());
        route_annotation_key(&mut controller, route_key(KeyCode::Enter)).unwrap();
        assert_eq!(
            controller
                .view_state()
                .annotation_editor
                .expect("validation stays in the projected editor")
                .error
                .as_deref(),
            Some("Annotation text cannot be empty")
        );

        for key in [
            route_key(KeyCode::Char('q')),
            route_key(KeyCode::Char('e')),
            route_key(KeyCode::Char('d')),
            KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT),
            route_key(KeyCode::Char('y')),
        ] {
            let effects = route_annotation_key(&mut controller, key).expect("editor owns raw key");
            assert!(
                !effects.quit,
                "a printable modal key cannot leak to global quit"
            );
        }
        assert_eq!(controller.annotation_editor().unwrap().text(), "qedDy");
        let view = controller.view_state();
        let editor = view.annotation_editor.expect("typed editor projection");
        assert_eq!(editor.text, "qedDy");
        assert_eq!(editor.target.path, PathBuf::from("note.rs"));
        assert_eq!(editor.kind, crate::presenter::AnnotationEditorKind::Add);
        assert!(view.annotation_overview.is_none());
        drop(controller);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn annotation_overview_fixed_keys_route_before_globals_and_project_owned_rows() {
        use crossterm::event::KeyCode;

        let (mut controller, root) = route_controller("app-route-overview");
        controller.handle(crate::intent::Intent::AddAnnotation);
        for c in "note".chars() {
            route_annotation_key(&mut controller, route_key(KeyCode::Char(c))).unwrap();
        }
        route_annotation_key(&mut controller, route_key(KeyCode::Enter)).unwrap();
        controller.handle(crate::intent::Intent::ShowAnnotations);

        let view = controller.view_state();
        assert_eq!(view.annotation_count, 1);
        let overview = view.annotation_overview.expect("owned overview projection");
        assert_eq!(overview.cursor, 0);
        assert_eq!(overview.rows.len(), 1);
        assert_eq!(overview.rows[0].target.path, PathBuf::from("note.rs"));
        assert_eq!(overview.rows[0].note, "note");

        route_annotation_key(&mut controller, route_key(KeyCode::Char('e')))
            .expect("fixed edit key is routed to the overview");
        let editor = controller
            .view_state()
            .annotation_editor
            .expect("edit projection");
        assert_eq!(editor.kind, crate::presenter::AnnotationEditorKind::Edit);
        assert_eq!(editor.text, "note");
        route_annotation_key(&mut controller, route_key(KeyCode::Esc))
            .expect("editor cancel returns to overview");

        let effects = route_annotation_key(&mut controller, route_key(KeyCode::Char('d')))
            .expect("overview owns fixed delete");
        assert!(effects.redraw && !effects.quit);
        assert!(controller.annotations().is_empty());
        assert!(controller.annotation_list().is_some());

        let effects = route_annotation_key(&mut controller, route_key(KeyCode::Char('q')))
            .expect("overview owns fixed close");
        assert!(effects.redraw && !effects.quit, "q closes only the modal");
        assert!(!controller.annotation_modal_open());
        assert!(
            route_annotation_key(&mut controller, route_key(KeyCode::Char('q'))).is_none(),
            "without an annotation modal the key proceeds to normal global decoding"
        );
        drop(controller);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn quit_confirm_keys_route_before_globals() {
        use crossterm::event::KeyCode;

        // The gate the event loop matches on MUST cover the quit confirm: when it only covered the
        // overview/editor, `route_annotation_key` was never reached and `y`/`q`/`Esc` fell through
        // to global decoding, so the dialog was drawn but inert. Controller-level tests that call
        // `handle_discard_confirm_key` directly cannot see that hole; this drives the real gate.
        let (mut controller, root) = route_controller("app-route-quit-confirm");
        controller.handle(crate::intent::Intent::AddAnnotation);
        for c in "note".chars() {
            route_annotation_key(&mut controller, route_key(KeyCode::Char(c))).unwrap();
        }
        route_annotation_key(&mut controller, route_key(KeyCode::Enter)).unwrap();

        controller.handle(crate::intent::Intent::Close);
        assert!(
            controller.discard_confirm_open(),
            "the close raised the confirm"
        );
        assert!(
            controller.annotation_raw_keys_owned(),
            "the event loop's gate must own the confirm's keys"
        );

        let effects = route_annotation_key(&mut controller, route_key(KeyCode::Esc))
            .expect("the confirm owns esc");
        assert!(!effects.quit, "esc cancels");
        assert!(!controller.discard_confirm_open());

        controller.handle(crate::intent::Intent::Close);
        let effects = route_annotation_key(&mut controller, route_key(KeyCode::Char('y')))
            .expect("the confirm owns y");
        assert!(effects.quit, "y copies and quits through the real route");

        drop(controller);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn switch_confirm_enter_routes_before_globals() {
        use crossterm::event::KeyCode;

        // The SwitchRoot variant's proceed key is `Enter`, not `q`. Every switch_confirm_* test
        // calls `handle_discard_confirm_key` directly, which cannot see whether the event loop's
        // gate routes to it: an `Enter` falling through to global decoding would pass them all.
        // That is exactly how the quit confirm shipped inert. (empanel round 1, lens-tests.)
        let (mut controller, root) = route_controller("app-route-switch-confirm");
        let second = tmp("app-route-switch-target");
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("other.rs"), "fn other() {}\n").unwrap();

        controller.handle(crate::intent::Intent::AddAnnotation);
        for c in "note".chars() {
            route_annotation_key(&mut controller, route_key(KeyCode::Char(c))).unwrap();
        }
        route_annotation_key(&mut controller, route_key(KeyCode::Enter)).unwrap();

        controller.re_root(&second);
        assert!(controller.discard_confirm_open(), "the switch confirmed");
        assert!(
            controller.annotation_raw_keys_owned(),
            "the event loop's gate must own the switch confirm's keys too"
        );

        let effects = route_annotation_key(&mut controller, route_key(KeyCode::Enter))
            .expect("the switch confirm owns Enter");
        assert!(!effects.quit, "proceeding with a switch is not a quit");
        assert!(!controller.discard_confirm_open());
        assert!(controller.annotations().is_empty(), "the switch proceeded");

        drop(controller);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(second);
    }

    #[test]
    fn side_by_side_renderer_adds_delta_flags_once_before_stdin() {
        assert_eq!(
            side_by_side_renderer(&["delta".into(), "-".into()]),
            ["delta", "--side-by-side", "--wrap-right-percent", "1", "-"]
                .map(String::from)
                .to_vec()
        );
        assert_eq!(
            side_by_side_renderer(&[
                "delta".into(),
                "--side-by-side".into(),
                "--wrap-right-percent".into(),
                "37".into(),
                "-".into()
            ]),
            ["delta", "--side-by-side", "--wrap-right-percent", "37", "-"]
                .map(String::from)
                .to_vec()
        );
    }

    #[test]
    fn side_by_side_renderer_leaves_custom_tools_unchanged() {
        let command = vec!["my-diff".into(), "--style=plain".into(), "-".into()];
        assert_eq!(side_by_side_renderer(&command), command);
    }

    #[test]
    fn bundled_style_is_found_in_the_executables_install_tree() {
        // A binary at <root>/target/release/<bin> resolves <root>/assets/markdown-style.json,
        // so glow is pointed at the bundled palette style (not the built-in `dark`).
        let root = tmp("bundled-present");
        std::fs::create_dir_all(root.join("assets")).unwrap();
        std::fs::write(root.join("assets/markdown-style.json"), "{}").unwrap();
        let exe = root.join("target/release/file-viewer");
        let s = bundled_style_path(Some(&exe)).expect("style found in the install tree");
        assert!(
            s.ends_with("markdown-style.json"),
            "points at the bundled style: {s}"
        );
        assert!(
            Path::new(&s).is_file(),
            "the referenced style file exists: {s}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_bundled_style_yields_none_and_never_consults_the_cwd() {
        // Security regression: the style is a trusted glow argument, located ONLY via the
        // executable's tree — never the cwd, which may be an untrusted viewed repo. Here the
        // exe's tree ships no asset, so we get None EVEN THOUGH the real cwd (this repo) ships
        // one. `markdown_style()` then falls back to glow's built-in `dark`.
        let root = tmp("bundled-absent"); // deliberately no assets/ created
        let exe = root.join("target/release/file-viewer");
        assert_eq!(
            bundled_style_path(Some(&exe)),
            None,
            "no asset in the install tree → None"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_executable_path_yields_none() {
        assert_eq!(bundled_style_path(None), None);
    }

    #[test]
    fn embedded_style_path_materializes_into_absolute_cache_dir_and_rejects_relative() {
        assert_eq!(embedded_style_path(None), None);
        assert_eq!(embedded_style_path(Some(Path::new("relative/cache"))), None);

        let dir = tmp("embedded-style");
        let path = embedded_style_path(Some(&dir)).expect("materializes into absolute cache dir");
        assert!(path.ends_with("markdown-style.json"), "{path}");
        let body = std::fs::read_to_string(&path).expect("style file written");
        assert_eq!(body, EMBEDDED_MARKDOWN_STYLE);
        assert!(
            serde_json::from_str::<serde_json::Value>(&body).is_ok(),
            "embedded markdown style must be valid JSON"
        );
        // Stale cached palette from an older version must be refreshed to EMBEDDED_MARKDOWN_STYLE.
        std::fs::write(&path, r#"{"stale":true}"#).unwrap();
        let refreshed = embedded_style_path(Some(&dir)).expect("refreshes stale cache file");
        assert_eq!(refreshed, path);
        assert_eq!(
            std::fs::read_to_string(&refreshed).unwrap(),
            EMBEDDED_MARKDOWN_STYLE
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn markdown_style_with_falls_back_to_embedded_palette_for_standalone_binary() {
        let exe_dir = tmp("standalone-exe");
        let cache_dir = tmp("standalone-cache");
        let exe = exe_dir.join("bin/file-viewer");
        let chosen = markdown_style_with(Some(&exe), Some(&cache_dir));
        assert_ne!(
            chosen, "dark",
            "standalone binary with a valid cache dir must use materialized palette, not dark"
        );
        assert!(chosen.ends_with("markdown-style.json"), "{chosen}");
        assert_eq!(
            std::fs::read_to_string(&chosen).unwrap(),
            EMBEDDED_MARKDOWN_STYLE
        );
        // When both bundled and cache are unavailable, degrades to glow's built-in `dark`.
        assert_eq!(markdown_style_with(Some(&exe), None), "dark");
        let _ = std::fs::remove_dir_all(&exe_dir);
        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn attach_host_with_wires_rex_herdr_and_standalone_without_cross_talk() {
        use std::sync::{Arc, Mutex};

        struct RecordingHerdr(Arc<Mutex<Vec<Vec<String>>>>);
        impl crate::herdr::HerdrCli for RecordingHerdr {
            fn run(&self, args: &[&str]) -> io::Result<()> {
                self.0
                    .lock()
                    .unwrap()
                    .push(args.iter().map(|s| s.to_string()).collect());
                Ok(())
            }
            fn run_json(&self, args: &[&str]) -> io::Result<String> {
                self.0
                    .lock()
                    .unwrap()
                    .push(args.iter().map(|s| s.to_string()).collect());
                Ok("[]".into())
            }
        }

        struct RecordingRex(Arc<Mutex<Vec<Vec<String>>>>);
        impl crate::rex::RexCli for RecordingRex {
            fn run_json(&self, args: &[&str]) -> io::Result<String> {
                self.0
                    .lock()
                    .unwrap()
                    .push(args.iter().map(|s| s.to_string()).collect());
                Ok(r#"{"blocks":[]}"#.into())
            }
        }

        struct StubGit;
        impl crate::controller::GitService for StubGit {
            fn status(&self) -> std::collections::BTreeMap<PathBuf, crate::git::Status> {
                std::collections::BTreeMap::new()
            }
            fn changed_set(
                &self,
                _baseline: crate::git::Baseline,
            ) -> std::collections::BTreeMap<PathBuf, crate::git::Status> {
                std::collections::BTreeMap::new()
            }
            fn diff(&self, _path: &Path, _baseline: crate::git::Baseline, _full: bool) -> String {
                String::new()
            }
            fn diff_directory(&self, _rel: &Path, _baseline: crate::git::Baseline) -> String {
                String::new()
            }
        }
        struct StubContent;
        impl crate::controller::ContentProvider for StubContent {
            fn render(
                &self,
                _path: &Path,
                _mode: crate::view_policy::ViewMode,
                _diff: Option<&str>,
            ) -> crate::controller::RenderResult {
                crate::controller::RenderResult {
                    content: ratatui::text::Text::raw("ok"),
                    notices: Vec::new(),
                    source: Some(vec!["ok".into()]),
                }
            }
        }
        struct StubEditor;
        impl crate::controller::EditorHandoff for StubEditor {
            fn open(&mut self, _file: &Path) -> crate::controller::EditorOutcome {
                crate::controller::EditorOutcome::NoTakeover
            }
        }
        struct StubClipboard;
        impl crate::controller::Clipboard for StubClipboard {
            fn copy(&mut self, _text: &str) -> io::Result<()> {
                Ok(())
            }
        }

        let make_ctrl = |root: &Path, is_git: bool| {
            let components = crate::controller::Components {
                providers: Box::new(move |_| crate::controller::RootProviders {
                    git: std::sync::Arc::new(StubGit),
                    content: Box::new(StubContent),
                }),
                editor: Box::new(StubEditor),
                clipboard: Box::new(StubClipboard),
                renderers: None,
            };
            Controller::new(
                crate::root::Resolved {
                    root: root.to_path_buf(),
                    is_git_repo: is_git,
                    repo_root: is_git.then(|| root.to_path_buf()),
                    is_worktree: false,
                    base_branch: None,
                },
                crate::git::Baseline::Head,
                components,
            )
        };
        let root = tmp("attach-host");
        std::fs::write(root.join("a.txt"), "hi\n").unwrap();
        // Initialize git so `W` runs the Rex overlay query and proves REX_SESSION vs REX_BLOCK
        // are not swapped! Scrub repo-redirecting env vars so git hooks/worktree vars never hijack it.
        let mut git_cmd = std::process::Command::new("git");
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_CONFIG",
        ] {
            git_cmd.env_remove(var);
        }
        let _ = git_cmd
            .args(["init", "-q", "-b", "main"])
            .current_dir(&root)
            .status();

        // 1. Rex environment: wires Rex (NOT Herdr), preserves session_id vs block_id order.
        let herdr_calls = Arc::new(Mutex::new(Vec::new()));
        let rex_calls = Arc::new(Mutex::new(Vec::new()));
        let mut ctrl = make_ctrl(&root, true);
        let detected = attach_host_with(
            &mut ctrl,
            None,
            |k| match k {
                "REX_SESSION" => Some("session:abc".into()),
                "REX_BLOCK" => Some("block:xyz".into()),
                _ => None,
            },
            || Box::new(RecordingHerdr(Arc::clone(&herdr_calls))),
            || Box::new(RecordingRex(Arc::clone(&rex_calls))),
        );
        assert_eq!(detected, crate::rex::DetectedHost::Rex);
        ctrl.handle(crate::intent::Intent::OpenFullscreen);
        assert!(herdr_calls.lock().unwrap().is_empty());
        assert_eq!(
            rex_calls.lock().unwrap().as_slice(),
            &[vec!["zoom".to_string(), "--on".to_string()]]
        );
        // Teardown hook releases Rex zoom even when the event loop exits with an I/O error.
        let err = finish_session(&mut ctrl, Err(io::Error::other("broken pipe"))).unwrap_err();
        assert_eq!(err.to_string(), "broken pipe");
        // `W` queries `block ls --json -s session:abc` (proving session_id and block_id were not
        // swapped during startup wiring).
        ctrl.handle(crate::intent::Intent::SwitchWorktree);
        assert_eq!(
            rex_calls.lock().unwrap().as_slice(),
            &[
                vec!["zoom".to_string(), "--on".to_string()],
                vec!["zoom".to_string(), "--off".to_string()],
                vec![
                    "block".to_string(),
                    "ls".to_string(),
                    "--json".to_string(),
                    "-s".to_string(),
                    "session:abc".to_string(),
                ],
            ]
        );

        // 2. Standalone environment: wires neither Herdr nor Rex.
        let herdr_calls = Arc::new(Mutex::new(Vec::new()));
        let rex_calls = Arc::new(Mutex::new(Vec::new()));
        let mut ctrl = make_ctrl(&root, false);
        let detected = attach_host_with(
            &mut ctrl,
            None,
            |_| None,
            || Box::new(RecordingHerdr(Arc::clone(&herdr_calls))),
            || Box::new(RecordingRex(Arc::clone(&rex_calls))),
        );
        assert_eq!(detected, crate::rex::DetectedHost::Standalone);
        ctrl.handle(crate::intent::Intent::OpenFullscreen);
        assert!(herdr_calls.lock().unwrap().is_empty());
        assert!(rex_calls.lock().unwrap().is_empty());

        // 3. Herdr environment: wires Herdr (NOT Rex).
        let herdr_calls = Arc::new(Mutex::new(Vec::new()));
        let rex_calls = Arc::new(Mutex::new(Vec::new()));
        let mut ctrl = make_ctrl(&root, false);
        let detected = attach_host_with(
            &mut ctrl,
            Some("ws-1".into()),
            |k| (k == "HERDR_ENV").then(|| "1".into()),
            || Box::new(RecordingHerdr(Arc::clone(&herdr_calls))),
            || Box::new(RecordingRex(Arc::clone(&rex_calls))),
        );
        assert_eq!(detected, crate::rex::DetectedHost::Herdr);
        ctrl.handle(crate::intent::Intent::OpenFullscreen);
        assert!(rex_calls.lock().unwrap().is_empty());
        assert_eq!(herdr_calls.lock().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn markdown_renderer_forces_a_concrete_glow_style() {
        // Regression: glow's default `auto` style degrades to the plain "notty" renderer when
        // stdout is a pipe (as the viewer always captures it), leaving literal `#`/`**`. A
        // concrete `-s` style (the bundled file or `dark`) must be passed, and `-w 0` must
        // follow `-w` to disable glow's line-padding (else blank-row gaps in a narrow pane).
        let r = default_renderers();
        let s = r.markdown.iter().position(|a| a == "-s");
        assert!(
            s.is_some_and(|i| r.markdown.get(i + 1).is_some_and(|v| !v.is_empty())),
            "a concrete -s style is passed: {:?}",
            r.markdown
        );
        let w = r.markdown.iter().position(|a| a == "-w");
        assert!(
            w.is_some_and(|i| r.markdown.get(i + 1).is_some_and(|v| v == "0")),
            "glow width disabled with `-w 0`: {:?}",
            r.markdown
        );
    }

    #[test]
    fn settings_wired_maps_each_opener_to_its_own_label_and_resolves_the_editor() {
        use crate::opener::OsKind;
        // The wiring `run` does, minus the terminal: Open and Reveal must not be crossed, and the
        // editor must follow config > `$EDITOR` > platform default.
        let eff = crate::config::EffectiveSettings {
            editor: Some(std::ffi::OsString::from("nvim")),
            ..crate::config::resolve(&crate::config::Config::default(), |_| None)
        };
        let w = settings_wired(
            &eff,
            Baseline::Base,
            OsKind::Mac,
            Some(std::ffi::OsString::from("vi")),
        );
        assert_eq!(
            w.editor,
            Some(std::ffi::OsString::from("nvim")),
            "config wins"
        );
        assert_eq!(
            w.open,
            crate::opener::default_opener_display(OsKind::Mac, crate::opener::OpenAction::Open)
        );
        assert_eq!(
            w.reveal,
            crate::opener::default_opener_display(OsKind::Mac, crate::opener::OpenAction::Reveal)
        );
        assert_ne!(
            w.open, w.reveal,
            "Open and Reveal labels must not be crossed"
        );

        // No config editor: the platform default is what the row must report.
        let bare = crate::config::resolve(&crate::config::Config::default(), |_| None);
        let w = settings_wired(
            &bare,
            Baseline::Head,
            OsKind::Linux,
            Some(std::ffi::OsString::from("vi")),
        );
        assert_eq!(w.baseline, Baseline::Head);
        assert_eq!(w.editor, Some(std::ffi::OsString::from("vi")));
    }

    #[test]
    fn syntax_renderer_forces_color_and_line_numbers() {
        // bat, like glow, must be told to colorize since its output is piped, not a TTY; and
        // `--style=numbers` shows the line-number gutter the viewer wants for code.
        let r = default_renderers();
        assert!(
            r.syntax.iter().any(|a| a == "--color=always"),
            "bat color forced: {:?}",
            r.syntax
        );
        assert!(
            r.syntax.iter().any(|a| a == "--style=numbers"),
            "bat line numbers: {:?}",
            r.syntax
        );
    }

    /// A `LiveContent` whose markdown delegate echoes back the `-w` value it was actually invoked
    /// with (as `W=<n>`), so a test can prove the pane width was threaded into glow's `-w`. The
    /// base `-w` is `0` (matching the real default), so an unknown/zero width reads back `W=0`.
    #[cfg(unix)]
    fn echoing_md_content(root: &Path) -> LiveContent {
        LiveContent {
            root: root.to_path_buf(),
            renderers: Renderers {
                // `sh -c SCRIPT sh -w 0 -`: inside SCRIPT, `$2` is the token after `-w`, which
                // `render_at_width` rewrites (via `with_wrap_width`) to the requested width.
                // `cat >/dev/null` drains the piped (untrusted) stdin so the writer never hits a
                // broken pipe.
                markdown: vec![
                    "sh".into(),
                    "-c".into(),
                    "printf 'W=%s' \"$2\"; cat >/dev/null".into(),
                    "sh".into(),
                    "-w".into(),
                    "0".into(),
                    "-".into(),
                ],
                diff: vec!["cat".into()],
                full_diff: vec!["cat".into()],
                syntax: vec!["cat".into()],
                timeout: Duration::from_secs(5),
            },
            caps: Caps::default(),
        }
    }

    /// End-to-end wiring: a NON-default cap on `LiveContent` must reach `classify` and truncate,
    /// guarding the `eff.preview_caps()` → `LiveContent.caps` → `render::classify(.., self.caps)`
    /// thread that the config/render unit tests each cover only on their own side.
    #[cfg(unix)]
    #[test]
    fn livecontent_threads_a_configured_cap_into_classify() {
        let root = tmp("cfg-cap-wiring");
        let file = root.join("many.txt");
        std::fs::write(&file, "line\n".repeat(200)).unwrap(); // 200 lines, well under the default cap
        let content = LiveContent {
            root: root.clone(),
            renderers: Renderers {
                markdown: vec!["cat".into()],
                diff: vec!["cat".into()],
                full_diff: vec!["cat".into()],
                syntax: vec!["cat".into()],
                timeout: Duration::from_secs(5),
            },
            // A 50-line cap the default would never apply — proves the injected cap is what bites.
            caps: Caps {
                max_lines: 50,
                max_bytes: 1024 * 1024,
            },
        };
        let out = content.render_at_width(
            &file,
            ViewMode::SyntaxContent,
            None,
            None,
            None,
            DiffRenderMode::default(),
        );
        assert!(
            out.notices.iter().any(|n| n.contains("50-line")),
            "the configured 50-line cap must reach classify through LiveContent: {:?}",
            out.notices
        );
    }

    #[cfg(unix)]
    fn flatten_content(r: &RenderResult) -> String {
        r.content
            .lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect()
    }

    /// The table fix: rendered markdown at a known pane width hands glow `-w <width>` so it lays
    /// out (and wraps) tables to fit the pane, instead of overflowing at natural `-w 0` width and
    /// being shattered by the Presenter's re-wrap.
    #[cfg(unix)]
    #[test]
    fn render_at_width_points_markdown_wrap_at_the_pane_width() {
        let root = tmp("md-wrap-width");
        let md = root.join("doc.md");
        std::fs::write(&md, "| a | b |\n|---|---|\n| 1 | 2 |\n").unwrap();
        let content = echoing_md_content(&root);
        let out = content.render_at_width(
            &md,
            ViewMode::RenderedMarkdown,
            None,
            Some(80),
            None,
            DiffRenderMode::default(),
        );
        assert!(
            flatten_content(&out).contains("W=80"),
            "the pane width must reach glow's -w: {:?}",
            flatten_content(&out)
        );
    }

    /// No width known yet (the first render, before the first draw has measured the pane) — glow
    /// keeps its `-w 0` (no wrap). The width-less `render` entry point delegates to the same path
    /// with `None`, so it too leaves `-w 0`.
    #[cfg(unix)]
    #[test]
    fn render_at_width_leaves_wrap_unbounded_without_a_pane_width() {
        let root = tmp("md-wrap-none");
        let md = root.join("doc.md");
        std::fs::write(&md, "# Title\n").unwrap();
        let content = echoing_md_content(&root);
        // Explicit None, an inert zero width, and the width-less `render` all keep the base `-w 0`.
        for w in [None, Some(0)] {
            let out = content.render_at_width(
                &md,
                ViewMode::RenderedMarkdown,
                None,
                w,
                None,
                DiffRenderMode::default(),
            );
            assert!(
                flatten_content(&out).contains("W=0"),
                "width {w:?} must leave -w at 0: {:?}",
                flatten_content(&out)
            );
        }
        let via_render = content.render(&md, ViewMode::RenderedMarkdown, None);
        assert!(
            flatten_content(&via_render).contains("W=0"),
            "the width-less render() must keep -w 0: {:?}",
            flatten_content(&via_render)
        );
    }

    #[test]
    fn base64_encode_matches_rfc4648_including_padding() {
        // Padding is what OSC 52 consumers expect; the partial-group cases are the easy ones to
        // get wrong. Vectors from RFC 4648 §10.
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        // A path with a slash exercises the '+/' tail of the alphabet via high bytes.
        assert_eq!(base64_encode(b"src/app.rs"), "c3JjL2FwcC5ycw==");
    }

    #[test]
    fn base64_confines_control_bytes_to_the_safe_alphabet() {
        // Security: the OSC 52 payload may carry an attacker-chosen file name (trust boundary
        // #1). Encoding must leave no ESC/BEL or other raw control byte that could break out of
        // the escape sequence — the output is strictly `[A-Za-z0-9+/=]`.
        let hostile = b"\x1b]52;c;evil\x07\x1b\\name\nwith\x07bel";
        let encoded = base64_encode(hostile);
        assert!(
            encoded
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')),
            "encoded output stays within the base64 alphabet: {encoded}"
        );
    }

    #[test]
    fn full_diff_renderer_adds_delta_line_numbers() {
        // The full-file diff view (AC-11) is delta WITH a line-number gutter — that gutter is
        // what makes it "the whole file with line numbers". The compact diff omits it.
        let r = default_renderers();
        assert_eq!(
            r.full_diff.first().map(String::as_str),
            Some("delta"),
            "full_diff uses delta: {:?}",
            r.full_diff
        );
        assert!(
            r.full_diff.iter().any(|a| a == "--line-numbers"),
            "full_diff shows line numbers: {:?}",
            r.full_diff
        );
        assert!(
            !r.diff.iter().any(|a| a == "--line-numbers"),
            "the compact diff does NOT add line numbers: {:?}",
            r.diff
        );
    }

    #[test]
    fn configured_double_click_file_reaches_the_initial_controller() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::layout::Rect;
        use std::sync::{Arc, Mutex};

        struct RecordingEditor(Arc<Mutex<Vec<PathBuf>>>);
        impl EditorHandoff for RecordingEditor {
            fn open(&mut self, file: &Path) -> EditorOutcome {
                self.0.lock().unwrap().push(file.to_path_buf());
                EditorOutcome::NoTakeover
            }
        }

        struct RecordingOpener(Arc<Mutex<Vec<PathBuf>>>);
        impl crate::opener::Opener for RecordingOpener {
            fn open(&mut self, path: &Path) -> crate::opener::OpenerOutcome {
                self.0.lock().unwrap().push(path.to_path_buf());
                crate::opener::OpenerOutcome::Launched
            }
            fn reveal(&mut self, _path: &Path) -> crate::opener::OpenerOutcome {
                crate::opener::OpenerOutcome::Launched
            }
        }

        let geom = crate::presenter::PaneGeometry {
            tree_inner: Some(Rect::new(1, 1, 30, 10)),
            ..Default::default()
        };
        let click = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 5,
            row: 1,
            modifiers: KeyModifiers::NONE,
        };

        // 1. open_in_editor flows through startup_controller into Controller.
        let root_ed = tmp("double-click-editor");
        let file_ed = root_ed.join("note.rs");
        std::fs::write(&file_ed, "fn main() {}\n").unwrap();
        let (cfg_ed, _) = crate::config::parse_config("double_click_file = \"open_in_editor\"\n");
        let eff_ed = crate::config::resolve(&cfg_ed, |_| None);
        let edited = Arc::new(Mutex::new(Vec::new()));
        let mut ctrl_ed = startup_controller(
            crate::root::Resolved {
                root: root_ed.clone(),
                is_git_repo: false,
                repo_root: None,
                is_worktree: false,
                base_branch: None,
            },
            &eff_ed,
            Components {
                providers: Box::new(|_| RootProviders {
                    git: Arc::new(RouteGit),
                    content: Box::new(RouteContent),
                }),
                editor: Box::new(RecordingEditor(Arc::clone(&edited))),
                clipboard: Box::new(RouteClipboard),
                renderers: None,
            },
        );
        ctrl_ed.set_pane_geometry(geom.clone());
        ctrl_ed.handle_mouse(click);
        ctrl_ed.handle_mouse(click);
        assert_eq!(
            *edited.lock().unwrap(),
            vec![file_ed],
            "startup_controller must wire double_click_file = open_in_editor"
        );
        assert!(!ctrl_ed.zoomed(), "open_in_editor must not zoom");
        drop(ctrl_ed);
        let _ = std::fs::remove_dir_all(root_ed);

        // 2. open_with_app flows through startup_controller into Controller.
        let root_app = tmp("double-click-app");
        let file_app = root_app.join("note.rs");
        std::fs::write(&file_app, "fn main() {}\n").unwrap();
        let (cfg_app, _) = crate::config::parse_config("double_click_file = \"open_with_app\"\n");
        let eff_app = crate::config::resolve(&cfg_app, |_| None);
        let opened = Arc::new(Mutex::new(Vec::new()));
        let mut ctrl_app = startup_controller(
            crate::root::Resolved {
                root: root_app.clone(),
                is_git_repo: false,
                repo_root: None,
                is_worktree: false,
                base_branch: None,
            },
            &eff_app,
            Components {
                providers: Box::new(|_| RootProviders {
                    git: Arc::new(RouteGit),
                    content: Box::new(RouteContent),
                }),
                editor: Box::new(RouteEditor),
                clipboard: Box::new(RouteClipboard),
                renderers: None,
            },
        );
        ctrl_app.set_opener(Box::new(RecordingOpener(Arc::clone(&opened))));
        ctrl_app.set_pane_geometry(geom);
        ctrl_app.handle_mouse(click);
        ctrl_app.handle_mouse(click);
        assert_eq!(
            *opened.lock().unwrap(),
            vec![file_app],
            "startup_controller must wire double_click_file = open_with_app"
        );
        assert!(!ctrl_app.zoomed(), "open_with_app must not zoom");
        drop(ctrl_app);
        let _ = std::fs::remove_dir_all(root_app);
    }

    /// Exercises the real Windows `OpenerSpawner::spawn_raw_arg` hand-off end to end: if
    /// `raw_arg` were replaced with `.arg()`, Rust would CRT-quote the entire command line,
    /// PowerShell would not execute `-Command`, and `/select,"<path>"` would not arrive unescaped.
    #[cfg(windows)]
    #[test]
    fn opener_spawner_raw_arg_preserves_explorer_select_quoting_on_windows() {
        let dir = tmp("win-raw-arg");
        let part = dir.join("cmdline.part");
        let out = dir.join("cmdline.txt");
        let probe_path = Path::new(r"C:/Users/me/My Repo\docs\a,b=c.pdf");
        let explorer_arg =
            crate::opener::windows_explorer_raw_arg(crate::opener::OpenAction::Reveal, probe_path)
                .unwrap();
        let explorer_text = explorer_arg.to_str().unwrap();
        assert_eq!(
            explorer_text,
            r#"/select,"C:\Users\me\My Repo\docs\a,b=c.pdf""#
        );

        let ps_escape = |p: &Path| p.display().to_string().replace('\'', "''");
        let part_ps = ps_escape(&part);
        let out_ps = ps_escape(&out);
        let raw = OsString::from(format!(
            "-NoProfile -NonInteractive -Command [IO.File]::WriteAllText('{part_ps}',[Environment]::CommandLine);Move-Item -LiteralPath '{part_ps}' -Destination '{out_ps}' # {explorer_text}"
        ));
        OpenerSpawner
            .spawn_raw_arg(OsStr::new("powershell.exe"), &raw)
            .expect("spawn powershell via OpenerSpawner::spawn_raw_arg");

        let deadline = Instant::now() + Duration::from_secs(15);
        while !out.exists() {
            assert!(
                Instant::now() < deadline,
                "powershell via OpenerSpawner::spawn_raw_arg did not write {out:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        let cmdline = std::fs::read_to_string(&out).unwrap();
        assert!(
            cmdline.contains(explorer_text),
            "expected verbatim {explorer_text:?} in Win32 command line, got: {cmdline:?}"
        );
        assert!(
            !cmdline.contains(r#""/select,"#),
            "CRT outer quoting must not wrap /select,: {cmdline:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
