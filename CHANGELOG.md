# Changelog

All notable changes to debrief are documented here. Entries cover `v0.6.0` onward.

## [0.6.11] - 2026-12-30

### Performance
- **Rendering & navigation**: viewport-bounded diff search highlights and binary-search `n`/`N` navigation (#2); streaming viewport display cells and lazy row cells (#3); viewport-bounded diffstat layout and rendering (#6); cached closed-merge fold status, sidebar auto-fit, and wide log fit (#9); fast-path 1-col wrap breaks/height with a 4-width LRU cache (#14); single-step early-exit log search (#15).
- **Syntax highlighting**: progressive viewport-first, parallel, deduped, cancellable, and LRU-cached syntax highlighting (#12).
- **Review & sessions**: viewport-bounded review markers, single-pass quit check, and metadata-gated `poll_reload` (#5); direct-key session loading on startup, paging, folds, and send (#10); ID-indexed `Review::restore` (#17); budgeted/indexed `]r`/`[r` jump targets and revision-guarded comment picker polls (#18).
- **VCS & watcher**: batched merge fold sizes/bubbles and no-op seen write skipping (#4); cached `.gitignore` walk pruning on ignored dirs (#7) and tracked `.gitignore` loading via `git ls-files` (#13); `git branch_revset` without `refs/heads` scans and deadlock-free `run_fed` (#11); O(N) `HashSet` bookmark deduplication in `Jj::branches()` (#16); non-blocking background `jj` working-copy snapshots (#19).

### Fixed
- Serve `debrief-follow` Unix socket clients concurrently with per-read deadlines and a live-PID guard so slow or stalled clients cannot block followers or delete active sockets (#8).

## [0.6.10] - 2026-12-29

### Added
- Multi-channel release packaging: Homebrew tap, Debian/Ubuntu APT, Arch Linux Pacman, Fedora/EPEL Copr, and static Linux musl tarballs (`docs/INSTALL.md`).
- Nix flake (`flake.nix`) with `debrief`, `debrief-debug`, overlay, and dev shell.

### Changed
- Collapse startup git/jj subprocess calls and load merge sizes, working-copy row, bubble marks, and file watchers asynchronously on worker threads.

### Fixed
- Keep the repo watcher active on working-tree watcher errors and refresh the tree when the watcher becomes ready.
- Track the startup working-copy request ID for initial cursor placement.

## [0.6.9] - 2026-11-28

### Fixed
- Detect rex from `$REX_BLOCK` alone without requiring `$REX_SESSION` (removed in Rex 0.1.0-preview.25), and omit `-s` when `$REX_SESSION` is unset so rex resolves the session from the block.

### Docs
- Put rex on parity with tmux in `docs/guide.md` and `docs/design.md`, including a `~/.config/rex/init.lua` `ctrl+h/j/k/l` passthrough snippet beside `~/.tmux.conf`.

## [0.6.8] - 2026-11-10

### Changed
- Release profile now uses fat LTO, a single codegen unit, and stripped symbols (~8.1 MB -> 5.3 MB on macOS arm64).

## [0.6.7] - 2026-11-07

### Added
- Wrap long rows in the unified diff view (`<leader>w` / `[view] wrap`), scrolling by screen lines.

## [0.6.6] - 2026-11-03

### Added
- Rex multiplexer support alongside tmux for `C-h/j/k/l` pane moves, `<leader>O` follow splits, `[view] tmux_zoom`, and `--follow` / `--goto` window scoping.

## [0.6.5] - 2026-10-31

### Added
- Editor following (`--follow` / `--goto`) and `<leader>O`, which opens `$EDITOR` in a tmux split beside debrief without suspending the TUI and keeps the diff cursor on the editor's line.

## [0.6.4] - 2026-10-27

### Added
- `K` shows the commit message popup on a line without comments; `gK` shows it anywhere.

## [0.6.3] - 2026-10-27

### Added
- Auto-hiding thumb-only scrollbars on long lists.

## [0.6.2] - 2026-10-22

### Added
- Merge folds in the log over the first-parent spine for git and jj: fold markers, bubble sizes, indentation and octopus glyphs, `h`/`l` and `zR`/`zM` to open/close folds, and `<leader>m` to toggle folding.
- Opening a merge commit marks its bubble seen; jj merges diff against their first parent and support old-side comments.

### Fixed
- Keep a path filter's hidden open commit when toggling `<leader>m`.
- Only flatten merges when a revset has multiple heads; drop stale fold answers instead of the live request.
- Show the commit ID and branch once in the header rather than repeating them in the status line.

## [0.6.1] - 2026-10-22

### Added
- Configurable git binary via `[vcs] git` and `DEBRIEF_GIT`.

### Changed
- Read the current branch once at startup rather than repeatedly.

## [0.6.0] - 2026-10-21

### Added
- Configurable `[theme]` section with built-in palettes, base16/base24 scheme files, per-colour overrides, syntax themes, and background fill.
- Show the repo root on the right of the status line in both the log and commit views.

### Fixed
- `]]` and `[[` step commits from the file list and commit list while keeping focus there.

### Docs
- Reorganised `config.default.toml` with section banners and prose examples.

[0.6.11]: https://github.com/martintrojer/debrief/compare/v0.6.10...v0.6.11
[0.6.10]: https://github.com/martintrojer/debrief/compare/v0.6.9...v0.6.10
[0.6.9]: https://github.com/martintrojer/debrief/compare/v0.6.8...v0.6.9
[0.6.8]: https://github.com/martintrojer/debrief/compare/v0.6.7...v0.6.8
[0.6.7]: https://github.com/martintrojer/debrief/compare/v0.6.6...v0.6.7
[0.6.6]: https://github.com/martintrojer/debrief/compare/v0.6.5...v0.6.6
[0.6.5]: https://github.com/martintrojer/debrief/compare/v0.6.4...v0.6.5
[0.6.4]: https://github.com/martintrojer/debrief/compare/v0.6.3...v0.6.4
[0.6.3]: https://github.com/martintrojer/debrief/compare/v0.6.2...v0.6.3
[0.6.2]: https://github.com/martintrojer/debrief/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/martintrojer/debrief/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/martintrojer/debrief/compare/v0.5.1...v0.6.0
