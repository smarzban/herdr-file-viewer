# Security

`file-viewer` is a **read-only** viewer that routinely opens **untrusted** content. It may
browse an agent's worktree, a fresh clone, or files from a collaborator. Its security controls
assume that this content is hostile.

## Threat model & mitigations

- **Read-only by construction.** The viewer never writes to the viewed directory or mutates the
  git repository. Every `git` call uses read-only subcommands; opening a file in an editor is a
  hand-off to an external process, not an in-app edit. The only viewer-owned writes are the
  safe-to-delete cache/advisory files in the viewer's own cache directory (listed under remote
  notices below) and explicit `file-viewer setup rex` configuration writes when the user invokes
  that setup subcommand.

- **External subprocesses are isolated from the viewed repository.** A running viewer keeps its
  process working directory on the viewed root so host tab launchers can identify which root a
  pane shows, but external tools (`glow`, `delta`, `bat`, `git`, `curl`, `herdr`, `rex`, editors,
  and openers) never resolve executables from or inherit that directory: bare program names are
  resolved from absolute `PATH` entries only (plus `%SystemRoot%\System32` / `%SystemRoot%` on
  Windows, skipping relative entries such as `.` and failing closed when absent), relative
  configured program paths are anchored to the launch directory before spawning, and child
  processes run in the launch directory or a fresh private temporary directory.

- **The viewer neutralizes terminal controls in untrusted file content.** External renderers receive
  content on **stdin**, never as a command argument, so a file name cannot inject an argument.
  Before display, the viewer strips cursor movement, screen controls, OSC, C1, and other control
  sequences. It keeps only SGR color and style information, which it maps to ratatui styles. A
  malicious file can paint text only inside the viewer's region. It cannot move the cursor, clear
  the screen, set the window title, or control the terminal.

- **Remote notices use isolated, bounded display-only data.** They use fixed official HTTPS sources
  off the UI thread under one 15-second deadline. Private Git discovery excludes viewed-repo
  configuration but inherits global/system proxy and CA configuration; curl inherits ambient proxy
  settings and installed curl CA/TLS behavior. Curl starts with `.curlrc` disabled, uses a fixed
  authority over HTTPS only, and follows no redirects. A 1 MiB document cap is enforced in memory
  and on disk: curl's `--max-filesize` cannot bound a length-less (chunked) response, so the
  transient body file's size is watched during the transfer and an over-cap transfer is killed
  mid-stream. Accepted display content is bounded further still (spotlight title and body,
  combined release-details text); `404` withdraws a spotlight, while every other failure
  becomes typed, fail-silent outcomes. Remote Markdown reaches the configured renderer only on
  stdin and passes the terminal-control neutralizer, with no content-triggered actions. The
  complete, atomic, safe-to-delete cache (`update-check.json`), explicit spotlight dismissal
  record (`spotlight-dismissal.json`), and (for standalone installs outside a plugin checkout) the
  materialized bundled Glow style (`markdown-style.json`) are the only persistent writes made
  during viewer sessions (outside explicit `file-viewer setup rex` runs). The bounded
  dismissal record stores the last dismissed accepted title/body separately, so remote refreshes
  cannot overwrite it. None of these files affects the viewed root or Git repository.

- **Git invocations are hardened in untrusted repositories.** Because the opened repo may be
  hostile, queries disable configured clean, smudge, and process filters, and use `--no-ext-diff` /
  `--no-textconv` to refuse diff/textconv programs. `diff.submodule=short` is forced on the same
  command so Git does not spawn a nested diff that would miss those flags and run a submodule
  `diff.external` or textconv. `status` and `diff` also pass `--ignore-submodules=dirty`, which
  takes precedence over per-submodule `ignore` settings (`submodule.<name>.ignore=none` or `all`),
  so Git does not hash a populated submodule's worktree and therefore does not run a filter
  configured only in that submodule. A changed submodule commit is still reported; content-only
  dirtiness inside a submodule is not (open the submodule directly as the root to review its inner
  changes). Git 2.40+
  also uses `--attr-source` to read worktree attributes from the empty tree. Concurrent hostile
  changes to Git configuration between filter inspection and query execution are outside this
  protection. `core.fsmonitor` and `core.hooksPath` are neutralized, `GIT_OPTIONAL_LOCKS=0`
  prevents index writes by `git status` and `diff.autoRefreshIndex=false` those by a diff that
  shows a patch, `GIT_NO_LAZY_FETCH=1`, an empty `GIT_ALLOW_PROTOCOL`, and
  `GIT_TERMINAL_PROMPT=0` block promisor lazy fetches, remote transports (`uploadpack`, `ssh`,
  `ext::`, and remote helpers), and interactive prompts (queries needing missing objects in a
  partial clone degrade to empty results instead of fetching or mutating `.git/objects`), and
  repo-redirecting
  environment variables (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_CONFIG`, …) are scrubbed so `git config`
  and later queries always inspect the same repository configuration. This hardening lives in a
  single shared builder so it cannot drift between callers.

- **A repository cannot move the viewed root.** Git's reported top-level is accepted only when it is
  the directory whose `.git` entry resolves to the git dir git actually discovered from the opened
  path. A `core.worktree` naming anything else (a sibling, an ancestor, or a path that differs only
  by trailing whitespace) is ignored: the viewer falls back to a plain browser at the launch
  directory, so no file read or git query follows the redirect.

- **Injection guards.** Host-supplied pane ids are validated before they reach an argv (so a
  flag-like id can't option-inject the herdr CLI). Paths are passed to `git` as raw `OsStr`
  arguments after a within-root check (no traversal above the root, no arbitrary reads).

- **Resource bounds.** File reads and captured renderer/diff output are size-capped, and external
  renderers run under a wall-clock timeout, so a huge or slow input degrades gracefully rather
  than hanging or exhausting memory. Project content search skips files over 1 MiB and keeps at
  most 500 matching lines.

- **Crash containment.** The viewer catches renderer failures, including a panic on the render
  worker, and shows a non-fatal notice or placeholder instead of crashing.

## Reporting a vulnerability

Report suspected vulnerabilities through a **GitHub private security advisory**. Open this
repository's Security page and select "Report a vulnerability." Do not open a public issue.

We will acknowledge the report and provide a fix or mitigation plan after triage.
