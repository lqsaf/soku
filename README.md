<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
  <img alt="soku logo" src="assets/logo.svg" width="128" height="128">
</picture>

# soku

**Accelerated `paru` & `pacman` wrapper for Arch Linux**

[![CI](https://github.com/lqsaf/soku/actions/workflows/ci.yml/badge.svg)](https://github.com/lqsaf/soku/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2024-orange.svg)](https://www.rust-lang.org/)

</div>

`soku` speeds up Arch Linux package updates by downloading repository packages and AUR sources over multiple concurrent HTTP connections, wrapped in a two-stage terminal UI.

---

## How it works

1. **Stage 1 — Parallel Downloads**
   Prefetches packages concurrently (`jobs`) and splits large files into parallel HTTP Range chunks (`chunks`) written directly via lock-free `pwrite` (`write_all_at`). `.sig` signature files are fetched quietly in the background.
2. **Stage 2 — Install & Build TUI**
   Runs `paru` inside a full-screen PTY (`ws_col = cols - 4`) with native colors, live `Ninja`/`CMake`/`cargo` progress in the header, collapsible package trees, PAM/fingerprint `sudo` support, and custom mouse text selection that never copies box borders.

## Installation

Requires `paru`, `pacman`, `sudo`, `openssl`, `pkg-config`, and a Rust toolchain (`edition = 2024`).

```bash
git clone https://github.com/lqsaf/soku.git
cd soku
./install.sh
```

`install.sh` compiles the release binary into `~/.local/bin/soku` and configures `~/.makepkg.conf` `DLAGENTS` so AUR source archives use chunked downloads as well.

Optional alias to use `soku` transparently in place of `paru`:

```bash
alias paru="soku"
```

## Commands

| Command | Description |
| --- | --- |
| `soku [paru args...]` | Run `paru` with parallel prefetch and two-stage TUI |
| `soku setup` | Launch the interactive TUI configuration wizard |
| `soku config` | Print config path and current settings |
| `soku demo` | Run an offline Stage 1 + Stage 2 UI demo |
| `soku dl <url> <out>` | Standalone chunked downloader (`makepkg` `DLAGENTS`) |
| `soku xfer <url> <out>` | `pacman` `XferCommand`-compatible downloader |

Environment overrides: `SOKU_JOBS`, `SOKU_CHUNKS`.

## Configuration

Stored at `~/.config/soku/config.toml` (created interactively on first run or via `soku setup`):

```toml
# ── Downloads ───────────────────────────────────────────────────
jobs = 5
chunks = 16
min_chunk_size_kib = 512

# ── Network ─────────────────────────────────────────────────────
timeout_secs = 30
retries = 3

# ── Interface ───────────────────────────────────────────────────
show_progress = true
fira_code = false
```

- `show_progress = false` switches to plain-text output.
- `fira_code = true` enables Fira Code progress bar and spinner glyphs (`U+EE00`–`U+EE0B`).

## Keybindings

### Stage 1 — Downloads
- `Space` / `p` — pause / resume all downloads
- `↑` / `↓` / `PgDn` / `Mouse Wheel` — scroll completed packages
- `PgUp` / `Home` / `g` — snap back to top (`[AUTO]`)
- `Ctrl+C` — clean exit

### Stage 2 — Install & Build
- `↑` / `↓` — move between packages in `Packages (N)` / `Aur (N)`
- `Enter` / `Space` / `←` / `→` / `Click` — expand or collapse package details
- `Tab` / `Esc` — return focus to prompt
- `PgUp` / `PgDn` / `End` — scroll build logs
- `Mouse Drag` — select & copy text without UI borders (OSC 52 + `wl-copy` / `xclip` / `xsel`)

## License

[MIT](LICENSE)
