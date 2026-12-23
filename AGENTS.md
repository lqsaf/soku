# AGENTS.md — `soku` (Rust)

## Goal
`soku` is a native Rust high-speed download accelerator, two-stage TUI, and `paru` wrapper for Arch Linux:
1. **Stage 1 — Download TUI (`src/tui.rs`, `src/downloader.rs`):**
   - Parallel package downloads (`tokio` async tasks, default `jobs = 5`) + multi-connection HTTP Range chunking (`pwrite`, default `chunks = 16`, `.pool_max_idle_per_host(32)`).
   - Full-screen adaptive TUI (`TIOCGWINSZ`) with `SIGINT`/`SIGTERM` cleanup like `btop`, and a "Terminal too small" guard below `48x10`.
   - Columnar table layout with invisible column dividers (`Package`, `Chnk`, `Progress`, `%`, `Downloaded`, `Speed`), responsive column hiding on narrow terminals, and 2-second rolling speed windows (both global and per-file).
   - Active downloads capped at `jobs` rows; remaining height dedicated to scrollable completed downloads (`↑`/`↓`, `PgDn`, mouse wheel) with `PgUp`/`Home`/`g` snapping back to `[AUTO]`.
   - Pause/Resume (`Space`/`p`) via `PauseGate` (`Notify`), freezing speed at `0 B/s` and excluding paused duration from elapsed/rolling windows.
   - `.sig` (`optional: true`) files download silently in the background without cluttering the TUI.
   - Optional Fira Code glyph support (`fira_code = true`): progress bars `U+EE00`–`U+EE05` and spinner `U+EE06`–`U+EE0B`.
   - Plain-text fallback mode (`show_progress = false` or `SOKU_IN_STAGE2=1`) emits throttled `\r` progress lines (`[42%] file (16x) ...`) and a completion summary.
2. **Stage 2 — Install & Build PTY TUI (`src/install_tui.rs`, `src/paru_wrapper.rs`):**
   - Runs `/usr/bin/paru` inside a PTY (`openpty` with `ws_col = cols - 4`, `PAGER=cat`, `SOKU_IN_STAGE2=1`, `CARGO_TERM_COLOR=always`, `CARGO_NET_GIT_FETCH_WITH_CLI=true`, `CARGO_NET_MULTIPLEXING=true`, and `GIT_CONFIG_*` for `HTTP/2` + `fetch.parallel=0`).
   - Single Stage 2 PTY combines stale `db.lck` cleanup, `sudo install`, and `exec paru` so `sudo` `tty_tickets` prompts at most once per Stage 2 session; `sudo` auth runs inside PTY TUI so PAM/fingerprint works natively.
   - Preserves SGR ANSI colors (`\x1b[...m`), strips `\x1b(B`, expands `\t` to spaces, handles `\x1b[<N>A` cursor-up, and defers `\r` clear (`cr_pending`) until the next `\x1b[K`/`\x1b[...m`/visible char so `cargo` `Fetch`/`Building` progress and `Compiling` colors are never lost.
   - Collapsible `Packages (N)` and `Aur (N)` trees (`▸`/`▾`) backed by `pacman -Si`/`-Qi` metadata: `↑`/`↓` jumps strictly between package rows, `Enter`/`Space`/`→`/`←` or mouse click toggles, `Tab`/`Esc` returns focus to the bottom prompt. Clears old confirmation screen on `Proceed with installation? [Y/n]` confirmation.
   - Live Stage 2 header parses `==> Making package:`, `(cur/tot)` hooks, `[cur/tot]` Ninja/CMake, `Downloading N crates` (`total - remaining`) / `Downloaded ...`, `Building [...] cur/tot`, and `Fetch [...] XX.X%` with Fira Code bar support.
   - Custom SGR mouse drag selection (`\x1b[?1000h\x1b[?1002h\x1b[?1006h`) using native `\x1b[7m` reverse video, edge auto-scrolling, soft-wrap-aware text extraction (`soft_wrapped` lines join without `\n`), and clipboard copy via OSC 52 + `wl-copy`/`xclip`/`xsel`.
   - Interactive prompt detection for `[Y/n]`, `[y/N]`, selection/number prompts, password prompts, and raw input.
3. **Interactive TUI Setup & XDG Config (`src/config.rs`, `src/setup_tui.rs`):**
   - Config stored at `${XDG_CONFIG_HOME:-$HOME/.config}/soku/config.toml`.
   - First-run interactive TUI wizard (and `soku setup`) with `SIGWINCH` live resize, viewport scrolling on short windows (`>= 11` rows), mouse click + clickable `<`/`>` arrows, fresh digit replacement, `r`/`R` reset, `*` modified markers, and `!` validation errors.
4. **Full `paru` flag compatibility & Demo (`src/paru_wrapper.rs`, `src/main.rs`):**
   - `soku demo` runs a self-contained offline Stage 1 + Stage 2 demo using a local throttled Range HTTP server and simulated `paru`/AUR prompts & logs.

## Architecture
- `src/main.rs` — CLI entrypoint (`dl`, `xfer`, `install-config`, `setup`, `config`, `demo`, or `paru` wrapper pass-through).
- `src/config.rs` — XDG `config.toml` parser/serializer and `DownloaderConfig` builder (`SOKU_JOBS` / `SOKU_CHUNKS` env overrides).
- `src/setup_tui.rs` — Interactive TUI configuration wizard.
- `src/downloader.rs` — Async `reqwest` Range prober, concurrent chunked downloader (`write_all_at`), retry/backoff, and atomic `.part` rename.
- `src/tui.rs` — Stage 1 adaptive full-screen TUI + plain-text mode + `PauseGate`.
- `src/install_tui.rs` — Stage 2 PTY install/build TUI with collapsible package trees, custom mouse selection, and prompt bar.
- `src/paru_wrapper.rs` — `sudo` cache/PAM handling, stale `db.lck` cleanup, in-TUI `pacman -Sy`, `pacman -Sp`/`-Sup` URL resolution, staging into `/var/cache/pacman/pkg/`, and Stage 2 / `exec` handoff.
- `tests/integration.rs` — Integration tests against a local `tokio::net::TcpListener` HTTP Range/redirect/404 test server.

## Conventions & Rules
- Build offline-friendly (`cargo build --release --offline`, `cargo test --offline`).
- Never corrupt partial files: always write to `.part` and atomically rename on completion.
- Use `write_all_at` (`pwrite`) for lock-free disjoint chunk writes.
- Always pass `cols - 4` as `ws_col` to Stage 2 PTY so child tools format output to the inner log width.
