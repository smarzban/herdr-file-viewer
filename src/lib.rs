//! file-viewer — a git-aware, read-only terminal file viewer for Rex, herdr, and standalone terminals.
//!
//! A library crate (the testable components) plus a thin binary (`src/main.rs` → [`run`]).

pub mod annotation;
pub mod app;
pub mod config;
pub mod context;
pub mod controller;
pub mod editor;
pub mod finder;
pub mod focus_policy;
pub mod fuzzy;
pub mod git;
pub mod help;
pub mod herdr;
pub mod highlight;
pub mod host;
pub mod index;
pub mod infile;
pub mod input;
pub mod intent;
pub mod launch;
pub mod open_target;
pub mod opener;
pub mod picker;
pub mod presenter;
pub mod preview;
pub mod preview_layout;
pub mod proc;
pub mod project_search;
pub mod prompt;
pub mod render;
pub mod repo_search;
pub mod rex;
pub mod root;
pub mod root_picker;
pub mod search;
pub mod setup_rex;
pub mod text_layout;
pub mod tree;
pub mod update;
pub mod view_policy;
pub mod worktree;

/// Entry point invoked by the binary. Wires the components and runs the event loop.
///
/// `open_flag` is the value of CLI `--open` when present (flag only; the env var is still
/// read inside [`app::run`] with flag-wins precedence). Delegates to [`app::run`], which
/// assembles the live components and drives the terminal loop until the user closes the
/// viewer (AC-20).
pub fn run(open_flag: Option<String>) -> std::io::Result<()> {
    app::run(open_flag)
}
