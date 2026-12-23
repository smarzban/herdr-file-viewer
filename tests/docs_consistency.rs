//! Docs definition-of-done checks: the user-facing docs actually carry the surface they document.
//!
//! Cheap, hermetic assertions that the canonical docs stay in sync with the code/config:
//! `docs/keys.md` documents the key surface (e.g. the `L` line-select and `O`/`R` hand-off keys),
//! `docs/configuration.md` documents the config file + `[keys]` remapping, the bundled
//! `config.example.toml` carries a commented assignment for every config key, the front-door README
//! links out to the reference docs, and the CHANGELOG has the release entry for line-select. These
//! guard the "docs match the feature in the same PR" rule so a future edit can't silently drop the
//! surface from the docs.
//!
//! (The `docs/keys.md` `## Keys` table is *additionally* checked against the keybinding registry in
//! a `src/input.rs` unit test — `keys_doc_table_documents_every_registry_action_ac21` — which can
//! see the `pub(crate)` registry an integration test cannot.)

const README: &str = include_str!("../README.md");
const KEYS_DOC: &str = include_str!("../docs/keys.md");
const CONFIG_DOC: &str = include_str!("../docs/configuration.md");
const CHANGELOG: &str = include_str!("../CHANGELOG.md");
const CONFIG_EXAMPLE: &str = include_str!("../config.example.toml");
const USAGE_DOC: &str = include_str!("../docs/usage.md");
const INSTALL_DOC: &str = include_str!("../docs/install.md");
const SECURITY: &str = include_str!("../SECURITY.md");
const ARCHITECTURE: &str = include_str!("../ARCHITECTURE.md");
const AGENT_SKILL: &str = include_str!("../skills/herdr-file-viewer/SKILL.md");
const OPEN_PANE_SCRIPT: &str = include_str!("../scripts/open-file-viewer.sh");
const OPEN_PANE_PS1: &str = include_str!("../scripts/open-file-viewer.ps1");
const OPEN_TAB_SCRIPT: &str = include_str!("../scripts/open-file-viewer-tab.sh");
const OPEN_AT_SCRIPT: &str = include_str!("../scripts/open-file-viewer-at.sh");
const SUMMONING_DOC: &str = include_str!("../docs/summoning.md");

/// The `--cwd` drift guard (#139).
///
/// `[[panes]].command` is relative, and herdr resolves it against `--cwd` — so a documented
/// `plugin pane open ... --cwd ...` fails to spawn the viewer (or, inside a built plugin checkout,
/// silently runs THAT checkout's binary). The shipped launchers never passed `--cwd`, so the docs
/// and the working argv had diverged unnoticed until a user hit it. Every doc that teaches the
/// launch is checked against the same rule the launchers follow, so this specific divergence fails
/// the build instead of reaching an agent.
#[test]
fn no_documented_launch_passes_cwd_to_plugin_pane_open() {
    // A launch block is any run of lines joined by trailing `\` continuations that mentions the
    // plugin-pane-open verb; `--cwd` must not appear inside one.
    fn launch_blocks(doc: &str) -> Vec<String> {
        let mut blocks = Vec::new();
        let mut current = String::new();
        for line in doc.lines() {
            let trimmed = line.trim_end();
            current.push(' ');
            current.push_str(trimmed.trim_end_matches('\\').trim());
            if !trimmed.ends_with('\\') {
                if current.contains("plugin pane open") {
                    blocks.push(current.clone());
                }
                current.clear();
            }
        }
        if current.contains("plugin pane open") {
            blocks.push(current);
        }
        blocks
    }

    for (name, doc) in [
        ("skills/herdr-file-viewer/SKILL.md", AGENT_SKILL),
        ("docs/usage.md", USAGE_DOC),
        ("scripts/open-file-viewer.sh", OPEN_PANE_SCRIPT),
        ("scripts/open-file-viewer-tab.sh", OPEN_TAB_SCRIPT),
        ("scripts/open-file-viewer-at.sh", OPEN_AT_SCRIPT),
        ("docs/summoning.md", SUMMONING_DOC),
    ] {
        for block in launch_blocks(doc) {
            assert!(
                !block.contains("--cwd"),
                "#139: {name} pairs `plugin pane open` with `--cwd`, which cannot spawn the \
                 relative pane command. Name the root with `--env HERDR_FILE_VIEWER_ROOT=<abs dir>` \
                 instead. Offending block: {block}"
            );
        }
    }

    // The guard is only meaningful while these docs actually teach the launch.
    assert!(
        AGENT_SKILL.contains("plugin pane open") && USAGE_DOC.contains("plugin pane open"),
        "the agent skill and usage doc must still document the launch command"
    );
}

/// Static complement to the executable config-to-launcher handoff tests in
/// `tests/open_direction.rs`: split launchers must not re-hardcode the old default, and the tab
/// launcher must stay outside this pane-only setting. Whether each split launcher actually probes
/// the binary is proved by executing it, not by searching raw script text where comments can satisfy
/// a `contains` assertion.
#[test]
fn split_launchers_do_not_hardcode_direction_and_tab_has_none() {
    for (name, script) in [
        ("scripts/open-file-viewer.sh", OPEN_PANE_SCRIPT),
        ("scripts/open-file-viewer.ps1", OPEN_PANE_PS1),
    ] {
        for hardcoded in ["--direction right", "'--direction', 'right'"] {
            assert!(
                !script.contains(hardcoded),
                "{name} hardcodes `{hardcoded}`, which makes the open_direction config key a \
                 silent no-op. Pass the probed value instead."
            );
        }
    }
    assert!(
        !OPEN_TAB_SCRIPT.contains("--direction"),
        "the tab launcher opens a tab, which has no direction — it must not grow a --direction flag"
    );
}

/// Whether `example` has a commented-out TOML assignment for `key` (a line that, after its leading
/// `#`, reads `key = ...`). Stronger than a bare substring: the key must appear as an actual
/// (commented) assignment, not merely as a word in prose.
fn has_commented_assignment(example: &str, key: &str) -> bool {
    example.lines().any(|l| {
        l.trim_start()
            .strip_prefix('#')
            .map(str::trim_start)
            .and_then(|rest| rest.strip_prefix(key))
            .map(|after| after.trim_start().starts_with('='))
            .unwrap_or(false)
    })
}

#[test]
fn usage_and_changelog_document_cjk_mouse_selection_width() {
    assert!(
        USAGE_DOC.contains("Character selection follows terminal cell width")
            && USAGE_DOC.contains("full-width CJK"),
        "usage must explain that drag selection follows displayed CJK cell width"
    );
    assert!(
        CHANGELOG.contains("Mouse selection now follows terminal cell width"),
        "changelog must record the CJK mouse-selection fix"
    );
}

#[test]
fn config_example_documents_every_config_key() {
    // Anti-drift: the bundled `config.example.toml` template must carry a commented-out ASSIGNMENT
    // for every scalar config key and the `[keys]` table header, so adding a `Config` field (or
    // demoting a key to prose only) without documenting it in the example fails the build. Keep this
    // list in lockstep with `Config`'s fields in `src/config.rs`.
    for key in [
        "editor",
        "markdown",
        "diff",
        "syntax",
        "open",
        "reveal",
        "hide_dotfiles",
        "show_ignored",
        "compact_dirs",
        "expand_changed",
        "changed_only",
        "changed_file_view",
        "baseline",
        "update_check",
        "confirm_discard",
        "scroll_lines",
        "double_click_file",
        "tree_width",
        "tree_position",
        "tree_max_cols",
        "open_direction",
        "preview_max_lines",
        "preview_max_kib",
    ] {
        assert!(
            has_commented_assignment(CONFIG_EXAMPLE, key),
            "config.example.toml must carry a commented-out `{key} = ...` assignment (not just prose)"
        );
    }
    assert!(
        CONFIG_EXAMPLE.lines().any(|l| l.trim() == "#[keys]"),
        "config.example.toml must carry the commented-out `[keys]` table header"
    );
    // The renderer stdin contract is the load-bearing correctness note (a custom renderer must read
    // stdin, e.g. glow/bat need a trailing `-`); pin that it is documented.
    assert!(
        CONFIG_EXAMPLE.contains("stdin"),
        "config.example.toml must document that renderers receive content on stdin"
    );
    // It must tell users to rename the copy to config.toml.
    assert!(
        CONFIG_EXAMPLE.contains("config.toml") && CONFIG_EXAMPLE.to_lowercase().contains("rename"),
        "config.example.toml must tell users to rename it to config.toml"
    );
    // Every setting line is commented out, so copying the file verbatim changes nothing: there must
    // be no active (uncommented) TOML assignment or table header.
    for (n, line) in CONFIG_EXAMPLE.lines().enumerate() {
        let t = line.trim_start();
        let active = !t.is_empty() && !t.starts_with('#');
        assert!(
            !active,
            "config.example.toml line {} must be commented out (got: {line:?})",
            n + 1
        );
    }
}

#[test]
fn configuration_doc_and_example_document_scroll_lines() {
    // AC-10: the mouse-wheel scroll-speed key must be documented in BOTH the configuration reference
    // and the bundled config.example.toml, so the feature ships with a discoverable, copy-pasteable
    // setting.
    assert!(
        CONFIG_DOC.contains("scroll_lines"),
        "docs/configuration.md must document the `scroll_lines` config key"
    );
    assert!(
        CONFIG_EXAMPLE.contains("scroll_lines"),
        "config.example.toml must document the `scroll_lines` config key"
    );
}

#[test]
fn configuration_doc_and_example_document_double_click_file() {
    assert!(
        CONFIG_DOC.contains("double_click_file"),
        "docs/configuration.md must document the `double_click_file` config key"
    );
    assert!(
        CONFIG_EXAMPLE.contains("double_click_file"),
        "config.example.toml must document the `double_click_file` config key"
    );
}

#[test]
fn configuration_doc_and_example_document_tree_layout() {
    // AC-13: the tree layout config keys must be documented in BOTH the configuration reference and
    // the bundled config.example.toml, so the feature ships with discoverable, copy-pasteable
    // settings.
    for key in ["tree_width", "tree_position", "tree_max_cols"] {
        assert!(
            CONFIG_DOC.contains(key),
            "docs/configuration.md must document the `{key}` config key"
        );
        assert!(
            CONFIG_EXAMPLE.contains(key),
            "config.example.toml must document the `{key}` config key"
        );
    }
}

#[test]
fn configuration_doc_and_example_document_preview_caps() {
    // The content-preview cap keys must be documented in BOTH the configuration reference and the
    // bundled config.example.toml, so the feature ships with discoverable, copy-pasteable settings.
    for key in ["preview_max_lines", "preview_max_kib"] {
        assert!(
            CONFIG_DOC.contains(key),
            "docs/configuration.md must document the `{key}` config key"
        );
        assert!(
            CONFIG_EXAMPLE.contains(key),
            "config.example.toml must document the `{key}` config key"
        );
    }
}

#[test]
fn configuration_doc_points_to_the_config_example_template() {
    // The configuration reference must point users at the bundled template and tell them to rename
    // the copy to config.toml.
    assert!(
        CONFIG_DOC.contains("config.example.toml"),
        "docs/configuration.md must point users at config.example.toml"
    );
    assert!(
        CONFIG_DOC.contains("config.toml") && CONFIG_DOC.to_lowercase().contains("rename"),
        "docs/configuration.md must tell users to rename the copy to config.toml"
    );
}

#[test]
fn keys_doc_documents_line_select_key() {
    assert!(
        KEYS_DOC.contains("line-select"),
        "docs/keys.md must document the `L` line-select mode"
    );
    assert!(
        KEYS_DOC.contains("`L`"),
        "docs/keys.md must mention the `L` key for line-select"
    );
}

#[test]
fn pinned_preview_resize_docs_describe_horizontal_space() {
    // The previews sit side-by-side. `{` / `}` move their shared horizontal divider; wording them
    // as vertical space would describe a different layout and mislead users configuring the keys.
    assert!(
        KEYS_DOC.contains("shrink / grow its horizontal share"),
        "docs/keys.md must describe pinned-preview resizing as changing its horizontal share"
    );
    for description in [
        "Give the pinned preview less horizontal space",
        "Give the pinned preview more horizontal space",
    ] {
        assert!(
            CONFIG_DOC.contains(description),
            "docs/configuration.md must describe pinned-preview resizing as changing horizontal space: {description}"
        );
    }
}

#[test]
fn keys_doc_documents_reveal_open_keys() {
    assert!(
        KEYS_DOC.contains("`O`"),
        "docs/keys.md must document the `O` open-with-default-app key"
    );
    assert!(
        KEYS_DOC.contains("`R`"),
        "docs/keys.md must document the `R` reveal-in-file-manager key"
    );
    let lower = KEYS_DOC.to_lowercase();
    assert!(
        lower.contains("open with default app"),
        "docs/keys.md `## Keys` must describe the `O` key as 'open with default app'"
    );
    assert!(
        lower.contains("reveal"),
        "docs/keys.md must describe the `R` key as 'reveal'"
    );
    assert!(
        lower.contains("file manager"),
        "docs/keys.md must describe the `R` key as revealing in the OS 'file manager'"
    );
}

#[test]
fn configuration_doc_documents_config_file() {
    // The configuration reference must document the config file: its path (herdr-provided + XDG
    // fallback) and every key.
    assert!(
        CONFIG_DOC.contains("config.toml"),
        "docs/configuration.md must name the config file config.toml"
    );
    assert!(
        CONFIG_DOC.contains("HERDR_PLUGIN_CONFIG_DIR"),
        "docs/configuration.md must name the herdr config-dir env var"
    );
    // XDG fallback location:
    assert!(
        CONFIG_DOC.contains(".config/herdr-file-viewer") || CONFIG_DOC.contains("XDG_CONFIG_HOME"),
        "docs/configuration.md must document the XDG fallback location"
    );
    for key in [
        "editor",
        "markdown",
        "diff",
        "syntax",
        "open",
        "reveal",
        "hide_dotfiles",
        "show_ignored",
        "compact_dirs",
        "expand_changed",
        "changed_only",
        "update_check",
        "confirm_discard",
    ] {
        assert!(
            CONFIG_DOC.contains(key),
            "docs/configuration.md must document the `{key}` key"
        );
    }
}

#[test]
fn help_overlay_docs_list_its_own_controls() {
    // `?` only opens help. While the overlay is open, handle_help_key and handle_help_mouse
    // own a fixed set that HELP_FOOTER_HINT summarizes: switch section, jump with 1-9, scroll,
    // and close (including `?`). The mouse wheel and a tab click are part of that set too.
    let keys_row = section(KEYS_DOC, "| _help overlay_", "\n");
    let usage = section(USAGE_DOC, "## In-app help", "\n## ");
    for phrase in [
        "`Tab` / `→`",
        "next section",
        "`Shift`+`Tab` / `←`",
        "previous",
        "`1`-`9`",
        "`j`/`k`",
        "`↓`/`↑`",
        "scroll",
        "mouse wheel",
        "clicking a tab",
        "`?` closes",
        "`Esc` / `q`",
    ] {
        assert!(
            keys_row.contains(phrase),
            "docs/keys.md help-overlay row must document {phrase:?}"
        );
        assert!(
            usage.contains(phrase),
            "docs/usage.md In-app help must document {phrase:?}"
        );
    }
}

fn section<'a>(document: &'a str, start: &str, end: &str) -> &'a str {
    let (_, remainder) = document
        .split_once(start)
        .unwrap_or_else(|| panic!("missing section start: {start}"));
    remainder
        .split_once(end)
        .map_or(remainder, |(section, _)| section)
}

#[test]
fn remote_notice_docs_keep_their_controls_and_boundaries() {
    let config = section(CONFIG_DOC, "update_check = true", "`tree_width`");
    assert!(
        config.contains("`update_check` governs"),
        "the update_check passage must say it governs remote notices"
    );
    assert!(
        config.contains("release details and project spotlights"),
        "the update_check passage must cover release details and project spotlights"
    );

    let usage = section(USAGE_DOC, "## Staying up to date", "\n## ");
    for required in [
        "across launches",
        "title or body changes",
        "release notices",
        "spotlight-dismissal.json",
        "**What's New** remains readable",
    ] {
        assert!(
            usage.contains(required),
            "remote-notice docs must explain {required:?}"
        );
    }
    assert!(
        usage.contains("display-only"),
        "remote notices must retain their display-only boundary"
    );
    assert!(
        usage.contains("never installs"),
        "remote notices must not imply an install action"
    );

    for document in [CONFIG_DOC, INSTALL_DOC] {
        assert!(
            document.contains("system `curl` is optional"),
            "docs must describe system curl as optional"
        );
        assert!(
            document.contains("document retrieval is unavailable"),
            "without curl, only document retrieval must be unavailable"
        );
    }

    // The next bullet heading bounds this slice. "- **Untrusted repository" is gone, and a
    // missing end marker makes section() return the rest of the file.
    let remote_notice = section(SECURITY, "**Remote notices", "- **Git invocations");
    assert!(
        remote_notice.contains("fixed official HTTPS sources"),
        "remote notices must use fixed official HTTPS sources"
    );
    assert!(
        remote_notice.contains("`404` withdraws a spotlight"),
        "an HTTP 404 must withdraw a spotlight"
    );
}

#[test]
fn configuration_doc_documents_keys_remapping() {
    // AC-22: the configuration reference must document the `[keys]` remapping surface -- that a
    // binding is written `intent_name = <key spec>` (a string AND an array example), that only
    // modifier-free keys are bindable (no Ctrl/Alt), and that a `[keys]` value replaces the action's
    // default keys.
    assert!(
        CONFIG_DOC.contains("[keys]"),
        "docs/configuration.md must name the `[keys]` remapping table"
    );
    // The `intent_name = <key spec>` form, shown by example in BOTH the string and the array shape.
    assert!(
        CONFIG_DOC.contains("refresh = \"g\""),
        "docs/configuration.md must show a single-string key spec (refresh = \"g\")"
    );
    assert!(
        CONFIG_DOC.contains("nav_up = [\"w\", \"Up\"]"),
        "docs/configuration.md must show an array key spec (nav_up = [\"w\", \"Up\"])"
    );
    // Only modifier-free keys are bindable: no Ctrl / Alt chords.
    assert!(
        CONFIG_DOC.contains("Ctrl") && CONFIG_DOC.contains("Alt"),
        "docs/configuration.md must state that Ctrl/Alt chords are not bindable"
    );
    // Precedence: a `[keys]` value replaces/overrides the action's default keys.
    assert!(
        CONFIG_DOC.to_lowercase().contains("replace"),
        "docs/configuration.md must state a `[keys]` value replaces the default keys"
    );
}

#[test]
fn readme_links_to_the_reference_docs() {
    // The slimmed front-door README must route readers to the moved reference pages, so the detail
    // that used to live inline is still one click away (and the link check keeps those targets real).
    for target in [
        "docs/keys.md",
        "docs/configuration.md",
        "docs/usage.md",
        "docs/README.md",
    ] {
        assert!(
            README.contains(target),
            "README.md must link to `{target}` so the reference docs are discoverable"
        );
    }
}

#[test]
fn keys_doc_documents_altgr_windows_scope() {
    // The AltGr explanation must retain: the term "AltGr" itself, that the inference is
    // Windows-only in scope, and the Crossterm 0.29 Windows-input rationale for why the chord is
    // ambiguous: the three facts a reader needs to trust the behavior on their platform. A
    // positive-content check (not a negative/brittle prose assertion), so future wording edits are
    // free as long as these three facts stay documented.
    assert!(
        KEYS_DOC.contains("AltGr"),
        "docs/keys.md must mention AltGr"
    );
    assert!(
        KEYS_DOC.contains("On Windows only") || KEYS_DOC.contains("Windows only"),
        "docs/keys.md must state the AltGr inference is Windows-only in scope"
    );
    assert!(
        KEYS_DOC.contains("Crossterm 0.29"),
        "docs/keys.md must explain the Crossterm 0.29 Windows-input behavior behind the AltGr \
         ambiguity"
    );
}

#[test]
fn changelog_documents_line_reference_release() {
    // The feature shipped in `[1.9.0]`; that section is its permanent CHANGELOG home. Slice from
    // its heading to the next release heading so the check stays anchored to this release's block.
    let start = CHANGELOG
        .find("## [1.9.0]")
        .expect("CHANGELOG.md must carry the `## [1.9.0]` section that introduced line-select");
    let rest = &CHANGELOG[start + "## [1.9.0]".len()..];
    let end = rest.find("\n## [").unwrap_or(rest.len());
    let section = &rest[..end];
    assert!(
        section.contains("### Added"),
        "the `## [1.9.0]` section must have an `### Added` heading (Keep-a-Changelog)"
    );
    assert!(
        section.to_lowercase().contains("line reference")
            || section.to_lowercase().contains("line-select"),
        "the `## [1.9.0]` `### Added` block must document the copy-line-reference feature"
    );
}

#[test]
fn pinned_preview_docs_cover_the_frozen_reference_contract() {
    // AC-40: pinning is deliberately more than a `p` row. Its session lifetime, captured origin,
    // focus routing, independent interaction state, narrow-layout floor, and read-only boundary
    // must stay discoverable across the feature guide, key/config reference, architecture map, and
    // the released changelog entry.
    for phrase in [
        "## Pinned previews",
        "frozen in-memory snapshot",
        "captured origin",
        "survives a worktree switch",
        "tree → active preview → pinned preview → tree",
        "Pinned: <path> — widen to view",
        "Confirming from a pinned preview moves focus to the active preview",
        "scroll positions and searches are independent",
        "unavailable from the pinned preview",
        "captured repo-relative path",
        "captured absolute path",
        "40-column floor",
        "the hidden pin persists",
        "preview divider",
        "{` / `}`",
        "drag the preview divider",
    ] {
        assert!(
            USAGE_DOC.contains(phrase),
            "docs/usage.md must document pinned-preview contract detail: {phrase:?}"
        );
    }

    for phrase in ["`p`", "`{` / `}`", "Shift", "AltGr", "preview divider"] {
        assert!(
            KEYS_DOC.contains(phrase),
            "docs/keys.md must document pinned-preview key detail: {phrase:?}"
        );
    }
    for phrase in [
        "pin_preview",
        "shrink_preview",
        "grow_preview",
        "Shift",
        "AltGr",
    ] {
        assert!(
            CONFIG_DOC.contains(phrase),
            "docs/configuration.md must document pinned-preview remapping detail: {phrase:?}"
        );
    }
    for module in ["`preview`", "`preview_layout`", "`focus_policy`"] {
        assert!(
            ARCHITECTURE.contains(module),
            "ARCHITECTURE.md must map the pinned-preview module: {module}"
        );
    }

    let released = section(CHANGELOG, "## [1.16.0]", "\n## [");
    assert!(
        released.contains("Pinned preview"),
        "CHANGELOG.md must include the pinned-preview feature in the 1.16.0 section"
    );
}
