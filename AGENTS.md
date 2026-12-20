# Agent Directives

## Project Specifics

- Name: Cliptoo
- Description: native background clipboard manager for Wayland / KDE Plasma 6.
- Tech: Rust 2024 workspace — `cliptoo-core` (lib) + `cliptoo` (bin). SQLite/FTS5 (`rusqlite`, bundled), Slint (Qt backend, SystemTrayIcon), Tokio, `wl-clipboard-rs` capture, `evdev`/uinput paste, `zbus` / `ashpd` for D-Bus integration and portal hotkeys (`org.freedesktop.portal.GlobalShortcuts`).

### Environment

- fish is the shell: user-facing commands must be fish-compatible.
- `bun` for JS/TS; `yay` (not paru) for AUR packages.
- `sudo` needs a password: give the exact command for the user to run.

### Key Files

- `src/core/src/` — cliptoo-core: `content/` parser + classifier, `db/` (schema, queries, pool), `settings.rs`, `logger.rs`, `maintenance/`, `color/`, `export.rs`, `transform.rs`.
- `src/ui/src/` — binary and OS integration: `main.rs` (wiring), `actions/` (paste, delete, merge, reorder callbacks), `preview.rs`, `edit.rs`, `helpers.rs`, `hotkeys/` (portal), `drag.rs` (only `unsafe`), `clipboard/`, `clip_control.rs` (capture rules + password detection), `settings/`, `theme/`.
- `src/ui/ui/*.slint` — windows and components; Rust types come from `build.rs` (`include_modules!`).
- `src/ui/lang/en/LC_MESSAGES/cliptoo.po` — translations; edit by hand (see Gotchas: never run `just translations`).
- `src/core/tests/` — integration tests (temp dirs, no fixtures).
- `packaging/PKGBUILD`, `justfile`, `lefthook.yml`, `cog.toml`, `scripts/sync_version.sh`.

### Workflow

- Check: `just check` (typos, clippy, format check, conventions, tests, build, workflow lint)
- Install: `just install` (runs sudo; confirm first)
- Dev: `just run`
- Format: `just format` (Rust and Slint)
- Build: `just build`; package: `just package`
- Website: `just website`; static build: `just website-build`

### Patterns

- New Slint callback or property: declare it in the `.slint` file, register the handler in a `setup_*()` fn under `src/ui/src/`, call that fn from `main.rs`. Inside handlers use `ui.as_weak()`; Slint properties are UI-thread only.
- DB access: `Arc<DbPool>` + `db.with(|conn| ...)`; add queries to `src/core/src/db/queries/`, migrations to `schema.rs`.
- Shared state: `Settings` is `Rc<RefCell<Settings>>` on the UI thread. Background tasks get `Arc<Mutex<_>>`, `tokio::sync::watch`, or `mpsc` channels — never the Slint handle's properties.
- Clip control: rule parsing/evaluation and password heuristics live in `src/ui/src/clip_control.rs`; rules and skip-password toggle persist in `Settings` and reach the listener through `Arc<Mutex<ClipControlState>>`. The listener applies them before classify/hash/insert; expiring clips store `clips.ExpiresAt`, are filtered from search/export, and are purged by `maintenance::spawn_expiry_purge`.
- Multi-window: each Slint window has its own `Theme` global; register it via `theme::register_*_theme_filler` so live theme changes reach it.
- Strings: wrap user-facing text in `@tr()`; `msgctxt` must match the enclosing component or global name.

### Gotchas

- `#![deny(unsafe_code)]` in both crates; the sole exception is `src/ui/src/drag.rs` (Qt FFI).
- `reqwest` uses `rustls-no-provider`: `main.rs` installs the ring provider before any client is built.
- `zbus` is pinned to 5 to match `ashpd`; bump both together.
- **Never run `just translations` or `slint-tr-extractor`.** The extractor exhausts RAM and swap (a 2 GB memory cap still thrashes) and the recipe truncates `cliptoo.po` before extraction, so a killed run leaves the catalog at 0 bytes. Add or update `.po` entries by hand. Only consider the extractor again after confirming a fixed version and running it against a copy with an explicit memory cap.

### Tools

- File tools (glob, grep, read, write, edit, shell) are called directly, never as `tools.*` inside execute. execute exposes only `browser.*`, `opencode.*`, and search results.

### File System Access

- Allowed: repository root and all contained files; `/tmp/opencode/*`.
- Read-Only: `.env*`, `.git/`, `.docs/`.
- Disallowed: everything else unless the user grants permission.
- Require confirmation: dependency changes, `sudo` / install / package commands, any operation outside the repo.
- Do not delete files or make destructive changes without confirmation.

### Verification

- Do not run test, lint, format or type-check commands unless the user asks; when they do, use the stage recipe (`just test`, `just lint`, `just format-check`), never the tool underneath.

### Release (Cocogitto)

Cocogitto is an external binary (`cargo install cocogitto` / `pacman -S cocogitto`); config in `cog.toml` (`tag_prefix = "v"`).

- `cog bump --auto` — bump from conventional commits, sync manifests (`scripts/sync_version.sh`), write `CHANGELOG.md`, commit, tag, push. `pre_bump_hooks` run tests + clippy first.
- Manual version: `cog bump --version 1.2.3`. Preview: `cog changelog`.
- Commit messages verified by `cog verify` (Merge/Revert lines bypass).

### Slint (mandatory)

1. Before writing Slint, read `.docs/.slint-docs/slint-docs-flat/gotchas.md` → `language-and-layout.md` → `interop.md`; never guess syntax. Widget/element properties + callbacks: `INDEX.md`.
2. Rust FFI: grep `interop.md` or fetch `https://docs.slint.dev/latest/docs/slint/<path>.md`. Child windows use `activate_window<C: slint::ComponentHandle>(ui: &C)`; soundness invariants in `src/ui/src/drag.rs`.
3. Slint: `WindowMoveArea`, `FlexboxLayout`, dynamic `z`, `spring` easing, model `push`/`remove`/`insert`, `string.starts-with`/`ends-with`/`replace-all` available. `Flickable.viewport-*` renamed to `content-*` (old names deprecated). Changelog: <https://github.com/slint-ui/slint/blob/master/CHANGELOG.md>.

---

## General Guidelines

### Code Changes

Apply these to code; answer other questions normally.

- Smallest complete change: reuse an existing helper the way the code does; else the stdlib or platform; else an installed dependency; else one line; else the minimum new code. No dependency for a few lines.
- Know the blast radius before editing: what it breaks for users (data it would destroy or expose, callers that stop working), and every caller, test, fixture, config and export it touches. Then finish it.
- Keep the codebase's structure: its layers, interfaces and conventions; improve incrementally, no rewrites; split files over 400 lines that mix concerns.
- When sizes tie, pick the option correct on edge cases; a one-liner that needs decoding is not short.
- For non-trivial work, propose the approach and confirm first, architectural changes included.
- No speculative options, flags, wrappers or "for later" code. Deletion beats addition: if the feature need not exist, say so in one line.
- Bug fix: root cause once in the shared code; moved or merged code keeps its validation and error handling.
- Never cut: input validation at trust boundaries, error handling that prevents data loss, security, accessibility, calibration the hardware needs, anything the user asked for.
- Named constants, no magic numbers; explicit types where the language has them; explicit error types, no suppressed exceptions.
- Comment only the non-obvious why; a known limit gets `shortcut: <the limit>, <when to upgrade>`.
- Docs: update existing ones when a public interface changes; create none unless asked.
- No git mutations (commit, push, reset, rebase, amend) unless instructed.
- KDE HIG; APCA over WCAG; international spelling.

### Testing

- Test only logic worth guarding. No tests for trivial changes or what the environment cannot verify (UI layout, click mapping).
- Risky logic (branching, loops, parsers, money, security, permissions) gets one small test or an assert-based self-check.

### Commits

- Print a conventional commit message in a fenced block on completion. Body only when the why is not obvious. The body is one line with no newlines.

### Style

- One idea per sentence and line. Answer first; at most two lines of support.
- Instructions: numbered, one action each, no recap.
- Essential facts only. A question ends with a one-sentence `TL;DR:`.
- No preamble, restating, hedging, disclaimers, self-reference, closing offers, alternatives, or footers.
- State a risk only with a concrete failure mode and trigger.
- Ask when requirements are ambiguous.
