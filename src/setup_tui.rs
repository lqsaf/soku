use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

use crate::config::{AppConfig, save_to_path};

static RESIZED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigwinch(_sig: libc::c_int) {
    RESIZED.store(true, Ordering::Relaxed);
}

fn install_sigwinch() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_sigwinch as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0; // Do not set SA_RESTART so poll() wakes immediately on resize
        libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
    }
}

fn reset_sigwinch() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
    }
}

struct RawTerminalGuard {
    orig_termios: libc::termios,
}

impl RawTerminalGuard {
    fn enter() -> Result<Self> {
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut orig) } != 0 {
            anyhow::bail!("tcgetattr failed");
        }
        let mut raw = orig;
        raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG);
        raw.c_iflag &= !(libc::IXON | libc::ICRNL);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;

        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &raw) } != 0 {
            anyhow::bail!("tcsetattr failed");
        }

        install_sigwinch();
        let mut err = io::stderr();
        // Enter alternate screen, hide cursor, enable SGR mouse tracking
        let _ = err.write_all(b"\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1006h\x1b[2J\x1b[H");
        let _ = err.flush();

        Ok(Self { orig_termios: orig })
    }
}

impl Drop for RawTerminalGuard {
    fn drop(&mut self) {
        reset_sigwinch();
        let mut err = io::stderr();
        let _ = err.write_all(b"\x1b[?1006l\x1b[?1000l\x1b[2J\x1b[H\x1b[?25h\x1b[?1049l");
        let _ = err.flush();
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &self.orig_termios);
        }
    }
}

fn get_terminal_size() -> (usize, usize) {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut ws) == 0
            && ws.ws_col > 0
            && ws.ws_row > 0
        {
            return (ws.ws_col as usize, ws.ws_row as usize);
        }
    }
    (80, 24)
}

fn pad_visible(s: &str, width: usize) -> String {
    let count = s.chars().count();
    if count == width {
        s.to_string()
    } else if count > width {
        if width <= 1 {
            return s.chars().take(width).collect();
        }
        let mut out: String = s.chars().take(width - 1).collect();
        out.push('…');
        out
    } else {
        format!("{s}{}", " ".repeat(width - count))
    }
}

#[derive(Debug, Clone)]
struct SetupState {
    initial: AppConfig,
    jobs: String,
    chunks: String,
    min_chunk_kib: String,
    timeout_secs: String,
    retries: String,
    show_progress: bool,
    fira_code: bool,
    configure_makepkg: bool,
    selected: usize,
    scroll_offset: usize,
    editing_fresh: bool,
    error_banner: Option<String>,
}

const ITEM_COUNT: usize = 9;

impl SetupState {
    fn from_config(cfg: AppConfig) -> Self {
        Self {
            jobs: cfg.jobs.to_string(),
            chunks: cfg.chunks.to_string(),
            min_chunk_kib: cfg.min_chunk_size_kib.to_string(),
            timeout_secs: cfg.timeout_secs.to_string(),
            retries: cfg.retries.to_string(),
            show_progress: cfg.show_progress,
            fira_code: cfg.fira_code,
            initial: cfg,
            configure_makepkg: true,
            selected: 0,
            scroll_offset: 0,
            editing_fresh: true,
            error_banner: None,
        }
    }

    fn select(&mut self, idx: usize) {
        self.selected = idx % ITEM_COUNT;
        self.editing_fresh = true;
        self.error_banner = None;
    }

    fn ensure_visible(&mut self, body_rows: usize) {
        if body_rows == 0 {
            return;
        }
        let max_offset = ITEM_COUNT.saturating_sub(body_rows);
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + body_rows {
            self.scroll_offset = self.selected + 1 - body_rows;
        }
        self.scroll_offset = self.scroll_offset.min(max_offset);
    }

    fn is_field_valid(&self, idx: usize) -> bool {
        match idx {
            0 => self.jobs.parse::<usize>().is_ok_and(|v| v >= 1),
            1 => self.chunks.parse::<usize>().is_ok_and(|v| (1..=64).contains(&v)),
            2 => self.min_chunk_kib.parse::<u64>().is_ok_and(|v| v >= 64),
            3 => self.timeout_secs.parse::<u64>().is_ok_and(|v| v >= 5),
            4 => self.retries.parse::<usize>().is_ok(),
            _ => true,
        }
    }

    fn all_valid(&self) -> bool {
        (0..=4).all(|i| self.is_field_valid(i))
    }

    fn is_field_modified(&self, idx: usize) -> bool {
        match idx {
            0 => self.jobs != self.initial.jobs.to_string(),
            1 => self.chunks != self.initial.chunks.to_string(),
            2 => self.min_chunk_kib != self.initial.min_chunk_size_kib.to_string(),
            3 => self.timeout_secs != self.initial.timeout_secs.to_string(),
            4 => self.retries != self.initial.retries.to_string(),
            5 => self.show_progress != self.initial.show_progress,
            6 => self.fira_code != self.initial.fira_code,
            _ => false,
        }
    }

    fn reset_selected(&mut self) {
        let def = AppConfig::default();
        match self.selected {
            0 => self.jobs = def.jobs.to_string(),
            1 => self.chunks = def.chunks.to_string(),
            2 => self.min_chunk_kib = def.min_chunk_size_kib.to_string(),
            3 => self.timeout_secs = def.timeout_secs.to_string(),
            4 => self.retries = def.retries.to_string(),
            5 => self.show_progress = def.show_progress,
            6 => self.fira_code = def.fira_code,
            7 => self.configure_makepkg = true,
            _ => {}
        }
        self.editing_fresh = true;
        self.error_banner = None;
    }

    fn reset_all(&mut self) {
        let sel = self.selected;
        let initial = self.initial.clone();
        *self = Self::from_config(AppConfig::default());
        self.initial = initial;
        self.selected = sel;
    }

    fn input_digit(&mut self, ch: char) {
        let fresh = self.editing_fresh;
        if let Some(f) = self.current_num_field_mut() {
            if fresh || f == "0" {
                f.clear();
            }
            if f.len() < 5 {
                f.push(ch);
            }
            self.editing_fresh = false;
            self.error_banner = None;
        }
    }

    fn input_backspace(&mut self) {
        let fresh = self.editing_fresh;
        if let Some(f) = self.current_num_field_mut() {
            if fresh {
                f.clear();
            } else {
                f.pop();
            }
            self.editing_fresh = false;
            self.error_banner = None;
        }
    }

    fn to_config(&self) -> AppConfig {
        AppConfig {
            jobs: self.jobs.parse::<usize>().ok().filter(|&v| v > 0).unwrap_or(5),
            chunks: self.chunks.parse::<usize>().ok().filter(|&v| v > 0).unwrap_or(16),
            min_chunk_size_kib: self
                .min_chunk_kib
                .parse::<u64>()
                .ok()
                .filter(|&v| v >= 64)
                .unwrap_or(512),
            timeout_secs: self
                .timeout_secs
                .parse::<u64>()
                .ok()
                .filter(|&v| v >= 5)
                .unwrap_or(30),
            retries: self.retries.parse::<usize>().unwrap_or(3),
            show_progress: self.show_progress,
            fira_code: self.fira_code,
        }
    }

    fn adjust_numeric(&mut self, delta: isize) {
        let step: isize = match self.selected {
            2 => 64,
            3 => 5,
            _ => 1,
        };
        let min_val: isize = match self.selected {
            2 => 64,
            3 => 5,
            4 => 0,
            _ => 1,
        };
        if let Some(field) = self.current_num_field_mut() {
            let cur: isize = field.parse().unwrap_or(min_val);
            let next = (cur + delta * step).max(min_val);
            *field = next.to_string();
            self.editing_fresh = true;
        }
    }

    fn current_num_field_mut(&mut self) -> Option<&mut String> {
        match self.selected {
            0 => Some(&mut self.jobs),
            1 => Some(&mut self.chunks),
            2 => Some(&mut self.min_chunk_kib),
            3 => Some(&mut self.timeout_secs),
            4 => Some(&mut self.retries),
            _ => None,
        }
    }
}

fn context_help_for(selected: usize) -> &'static str {
    match selected {
        0..=4 => " Up/Down Move │ Left/Right ± │ 0-9 Type │ r Reset │ R Reset All │ Esc Quit",
        5..=7 => " Up/Down Move │ Space/Click Toggle │ r Reset │ R Reset All │ Esc Quit",
        _ => " Up/Down Move │ Enter/Click Save & Continue │ R Reset All │ Esc Quit",
    }
}

fn parse_sgr_mouse(bytes: &[u8]) -> Option<(u16, u16, u16, bool)> {
    // Format: \x1b[<btn;x;yM (press) or m (release)
    if !bytes.starts_with(b"\x1b[<") {
        return None;
    }
    let last = *bytes.last()?;
    if last != b'M' && last != b'm' {
        return None;
    }
    let inner = std::str::from_utf8(&bytes[3..bytes.len() - 1]).ok()?;
    let mut parts = inner.split(';');
    let btn: u16 = parts.next()?.parse().ok()?;
    let x: u16 = parts.next()?.parse().ok()?;
    let y: u16 = parts.next()?.parse().ok()?;
    Some((btn, x, y, last == b'M'))
}

fn arrow_hit_test(x: u16, val_w: usize, cols: usize) -> Option<isize> {
    let cols = cols.max(20);
    let inner = cols.saturating_sub(2);
    let content_w = inner.min(78);
    let left_pad = inner.saturating_sub(content_w) / 2;

    // 1-indexed terminal X positions of '<' and '>' in `val_display` ("< {val} >")
    let x_left = (left_pad + content_w + 1).saturating_sub(val_w) as u16;
    let x_right = (left_pad + content_w) as u16;

    if x >= x_left && x <= x_left + 1 {
        Some(-1)
    } else if x >= x_right.saturating_sub(1) && x <= x_right {
        Some(1)
    } else {
        None
    }
}

fn render_too_small(cols: usize, rows: usize, min_cols: usize, min_rows: usize) -> String {
    if cols < 16 || rows < 5 {
        return "\x1b[HResize terminal".to_string();
    }
    let inner = cols - 2;
    let msgs = [
        "Terminal too small",
        &format!("Current: {cols}x{rows}"),
        &format!("Minimum: {min_cols}x{min_rows}"),
        "Please resize window",
    ];
    let mut out = String::from("\x1b[H");
    out.push_str(&format!("╭{}╮\n", "─".repeat(inner)));
    let body = rows - 2;
    let start_row = body.saturating_sub(msgs.len()) / 2;
    for r in 0..body {
        if r >= start_row && r - start_row < msgs.len() {
            let m = msgs[r - start_row];
            let m_len = m.chars().count();
            let line = if m_len >= inner {
                pad_visible(m, inner)
            } else {
                let lp = (inner - m_len) / 2;
                let rp = inner - m_len - lp;
                format!("{}{m}{}", " ".repeat(lp), " ".repeat(rp))
            };
            out.push_str(&format!("│\x1b[1;33m{line}\x1b[0m│\n"));
        } else {
            out.push_str(&format!("│{}│\n", " ".repeat(inner)));
        }
    }
    out.push_str(&format!("╰{}╯", "─".repeat(inner)));
    out
}

fn render_setup_frame(state: &mut SetupState, path_str: &str, cols: usize, rows: usize) -> String {
    const MIN_COLS: usize = 52;
    const MIN_ROWS: usize = 11;
    if cols < MIN_COLS || rows < MIN_ROWS {
        return render_too_small(cols, rows, MIN_COLS, MIN_ROWS);
    }
    let inner = cols.saturating_sub(2);
    let body_rows = rows.saturating_sub(9);
    state.ensure_visible(body_rows);

    let mut out = String::with_capacity(cols * rows + 512);
    out.push_str("\x1b[H");
    out.push_str(&format!("╭{}╮\n", "─".repeat(inner)));

    let title = pad_visible(" soku — Configuration Setup", inner);
    out.push_str(&format!("│\x1b[1;36m{title}\x1b[0m│\n"));
    let sub_text = if body_rows < ITEM_COUNT {
        let first = state.scroll_offset + 1;
        let last = (state.scroll_offset + body_rows).min(ITEM_COUNT);
        format!(" Config: {path_str} [{first}-{last}/{ITEM_COUNT}]")
    } else {
        format!(" Config file: {path_str}")
    };
    let sub = pad_visible(&sub_text, inner);
    out.push_str(&format!("│\x1b[2m{sub}\x1b[0m│\n"));
    out.push_str(&format!("├{}┤\n", "─".repeat(inner)));

    let items: [(&str, String, &str); ITEM_COUNT] = [
        (
            "Parallel package downloads",
            format!("{} pkgs", state.jobs),
            "Packages downloaded simultaneously (type digits or Left/Right)",
        ),
        (
            "Connections per file",
            format!("{} chunks", state.chunks),
            "Parts to split each large file into (type digits or Left/Right)",
        ),
        (
            "Minimum chunk size",
            format!("{} KiB", state.min_chunk_kib),
            "Files below 2x this size use 1 stream (Left/Right adjusts by 64)",
        ),
        (
            "Connection timeout",
            format!("{} sec", state.timeout_secs),
            "Seconds before retrying a stalled connection (Left/Right by 5)",
        ),
        (
            "Retries on error",
            format!("{} tries", state.retries),
            "Retry attempts per failed chunk or file (digits or Left/Right)",
        ),
        (
            "Full-screen TUI progress",
            if state.show_progress { "Enabled" } else { "Disabled" }.to_string(),
            "Show live download dashboard during installs (Space/Enter toggle)",
        ),
        (
            "Fira Code progress bar",
            if state.fira_code { "Enabled" } else { "Disabled" }.to_string(),
            "Use Fira Code glyphs U+EE00-U+EE05 for progress bars (Space/Enter)",
        ),
        (
            "Configure ~/.makepkg.conf (AUR)",
            if state.configure_makepkg { "Yes" } else { "No" }.to_string(),
            "Use multi-chunk downloads for AUR sources too (Space/Enter toggle)",
        ),
        (
            "Save & Continue",
            "Press Enter".to_string(),
            "Save settings to config.toml and continue",
        ),
    ];

    // Keep form compact and readable even on ultrawide terminals (max content width 78)
    let content_w = inner.min(78);
    let left_pad = (inner.saturating_sub(content_w)) / 2;
    let right_pad = inner.saturating_sub(content_w + left_pad);

    // Reserve: 4 header + 2 desc box + 3 footer = 9 fixed lines
    for slot in 0..body_rows {
        let r = state.scroll_offset + slot;
        if let Some((label, val, _)) = items.get(r) {
            let is_sel = r == state.selected;
            let is_valid = state.is_field_valid(r);
            let is_mod = state.is_field_modified(r);
            let prefix = match (is_sel, is_valid, is_mod) {
                (true, false, _) => "!> ",
                (false, false, _) => " ! ",
                (true, true, true) => "*> ",
                (false, true, true) => " * ",
                (true, true, false) => " > ",
                (false, true, false) => "   ",
            };
            let val_display = if !is_valid {
                format!("{val} (invalid)")
            } else if is_sel && r < 5 {
                format!("< {val} >")
            } else {
                format!("  {val}  ")
            };
            let val_w = val_display.chars().count();
            let label_w = content_w.saturating_sub(prefix.chars().count() + val_w + 2);
            let row_text = format!("{prefix}{} {val_display} ", pad_visible(label, label_w));
            let row_padded = pad_visible(&row_text, content_w);
            let lpad = " ".repeat(left_pad);
            let rpad = " ".repeat(right_pad);
            if !is_valid {
                if is_sel {
                    out.push_str(&format!("│{lpad}\x1b[1;37;41m{row_padded}\x1b[0m{rpad}│\n"));
                } else {
                    out.push_str(&format!("│{lpad}\x1b[1;31m{row_padded}\x1b[0m{rpad}│\n"));
                }
            } else if is_sel {
                out.push_str(&format!("│{lpad}\x1b[1;30;46m{row_padded}\x1b[0m{rpad}│\n"));
            } else if is_mod {
                out.push_str(&format!("│{lpad}\x1b[33m{row_padded}\x1b[0m{rpad}│\n"));
            } else {
                out.push_str(&format!("│{lpad}{row_padded}{rpad}│\n"));
            }
        } else {
            out.push_str(&format!("│{}│\n", " ".repeat(inner)));
        }
    }

    let desc = if let Some(err) = &state.error_banner {
        err.as_str()
    } else if !state.is_field_valid(state.selected) {
        match state.selected {
            0 => "Invalid: jobs must be >= 1",
            1 => "Invalid: chunks must be between 1 and 64",
            2 => "Invalid: minimum chunk size must be >= 64 KiB",
            3 => "Invalid: timeout must be >= 5 seconds",
            4 => "Invalid: retries must be a non-negative integer",
            _ => "Invalid value",
        }
    } else {
        items.get(state.selected).map(|i| i.2).unwrap_or("")
    };
    out.push_str(&format!("├{}┤\n", "─".repeat(inner)));
    let desc_color = if state.error_banner.is_some() || !state.is_field_valid(state.selected) {
        "\x1b[1;31m"
    } else {
        "\x1b[36m"
    };
    let desc_line = pad_visible(&format!(" {desc}"), inner);
    out.push_str(&format!("│{desc_color}{desc_line}\x1b[0m│\n"));
    out.push_str(&format!("├{}┤\n", "─".repeat(inner)));
    let help = pad_visible(context_help_for(state.selected), inner);
    out.push_str(&format!("│\x1b[2m{help}\x1b[0m│\n"));
    out.push_str(&format!("╰{}╯", "─".repeat(inner)));
    out
}

pub fn run_tui_setup_wizard(
    existing: Option<AppConfig>,
    path: &Path,
) -> Result<(AppConfig, bool, bool)> {
    let mut state = SetupState::from_config(existing.unwrap_or_default());
    let path_str = path.display().to_string();
    let _guard = RawTerminalGuard::enter()?;

    let mut stdin = io::stdin();
    let mut buf = [0u8; 32];
    let mut last_size = (0usize, 0usize);
    let mut dirty = true;

    loop {
        let size = get_terminal_size();
        if RESIZED.swap(false, Ordering::Relaxed) || size != last_size {
            if last_size != (0, 0) && size != last_size {
                let mut err = io::stderr();
                let _ = err.write_all(b"\x1b[2J");
                let _ = err.flush();
            }
            last_size = size;
            dirty = true;
        }

        if dirty {
            let frame = render_setup_frame(&mut state, &path_str, size.0, size.1);
            let mut err = io::stderr();
            let _ = err.write_all(frame.as_bytes());
            let _ = err.flush();
            dirty = false;
        }

        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let poll_res = unsafe { libc::poll(&mut pfd, 1, 100) };
        if poll_res <= 0 {
            continue;
        }

        let n = stdin.read(&mut buf)?;
        if n == 0 {
            continue;
        }
        dirty = true;
        let b = &buf[..n];

        if let Some((btn, x, y, pressed)) = parse_sgr_mouse(b) {
            if pressed {
                let body_rows = size.1.saturating_sub(9);
                let max_y = 4 + body_rows as u16;
                match btn {
                    // Left click inside visible body rows (1-indexed terminal row 5..=max_y)
                    0 if y >= 5 && y <= max_y => {
                        let row_idx = state.scroll_offset + (y - 5) as usize;
                        if row_idx < 5 {
                            let val_str = match row_idx {
                                0 => format!("{} pkgs", state.jobs),
                                1 => format!("{} chunks", state.chunks),
                                2 => format!("{} KiB", state.min_chunk_kib),
                                3 => format!("{} sec", state.timeout_secs),
                                _ => format!("{} tries", state.retries),
                            };
                            let val_w = val_str.chars().count() + 4; // "< {val} >"
                            state.select(row_idx);
                            if let Some(delta) = arrow_hit_test(x, val_w, size.0) {
                                state.adjust_numeric(delta);
                            }
                        } else if row_idx == 5 {
                            state.select(5);
                            state.show_progress = !state.show_progress;
                        } else if row_idx == 6 {
                            state.select(6);
                            state.fira_code = !state.fira_code;
                        } else if row_idx == 7 {
                            state.select(7);
                            state.configure_makepkg = !state.configure_makepkg;
                        } else if row_idx == 8 {
                            if state.all_valid() {
                                let cfg = state.to_config();
                                save_to_path(path, &cfg)?;
                                return Ok((cfg, state.configure_makepkg, true));
                            }
                            state.error_banner = Some("Fix invalid fields (marked with !) before saving".into());
                        }
                    }
                    // Scroll wheel up
                    64 => {
                        let next = state.selected.saturating_sub(1);
                        state.select(next);
                    }
                    // Scroll wheel down
                    65 => {
                        let next = (state.selected + 1).min(ITEM_COUNT - 1);
                        state.select(next);
                    }
                    _ => {}
                }
            }
            continue;
        }

        match b {
            // Ctrl+C or 'q' or Esc alone
            [3] | [b'q'] | [b'Q'] | [27] => {
                return Ok((state.to_config(), state.configure_makepkg, false));
            }
            // Up / k
            [27, b'[', b'A'] | [b'k'] => {
                let next = if state.selected == 0 { ITEM_COUNT - 1 } else { state.selected - 1 };
                state.select(next);
            }
            // Down / j / Tab
            [27, b'[', b'B'] | [b'j'] | [b'\t'] => {
                state.select((state.selected + 1) % ITEM_COUNT);
            }
            // Left / -
            [27, b'[', b'D'] | [b'-'] => match state.selected {
                5 => state.show_progress = !state.show_progress,
                6 => state.fira_code = !state.fira_code,
                7 => state.configure_makepkg = !state.configure_makepkg,
                _ => state.adjust_numeric(-1),
            },
            // Right / +
            [27, b'[', b'C'] | [b'+'] | [b'='] => match state.selected {
                5 => state.show_progress = !state.show_progress,
                6 => state.fira_code = !state.fira_code,
                7 => state.configure_makepkg = !state.configure_makepkg,
                _ => state.adjust_numeric(1),
            },
            // Reset current field
            [b'r'] => state.reset_selected(),
            // Reset all fields
            [b'R'] => state.reset_all(),
            // Space
            [b' '] => match state.selected {
                5 => state.show_progress = !state.show_progress,
                6 => state.fira_code = !state.fira_code,
                7 => state.configure_makepkg = !state.configure_makepkg,
                8 => {
                    if state.all_valid() {
                        let cfg = state.to_config();
                        save_to_path(path, &cfg)?;
                        return Ok((cfg, state.configure_makepkg, true));
                    }
                    state.error_banner = Some("Fix invalid fields (marked with !) before saving".into());
                }
                _ => {}
            },
            // Enter
            [b'\r'] | [b'\n'] => {
                if state.selected == 5 {
                    state.show_progress = !state.show_progress;
                } else if state.selected == 6 {
                    state.fira_code = !state.fira_code;
                } else if state.selected == 7 {
                    state.configure_makepkg = !state.configure_makepkg;
                } else if state.selected == 8 {
                    if state.all_valid() {
                        let cfg = state.to_config();
                        save_to_path(path, &cfg)?;
                        return Ok((cfg, state.configure_makepkg, true));
                    }
                    state.error_banner = Some("Fix invalid fields (marked with !) before saving".into());
                } else {
                    state.select((state.selected + 1) % ITEM_COUNT);
                }
            }
            // Backspace
            [127] | [8] => state.input_backspace(),
            // Digit input (first digit replaces existing value)
            [d] if d.is_ascii_digit() => state.input_digit(*d as char),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_setup_frame_width() {
        let mut state = SetupState::from_config(AppConfig::default());
        for sel in [0, 5, 7] {
            state.select(sel);
            for cols in [32, 45, 52, 80, 110] {
                let frame = render_setup_frame(&mut state, "~/.config/soku/config.toml", cols, 20);
                for line in frame.lines() {
                    let mut clean = String::new();
                    let mut chars = line.chars().peekable();
                    while let Some(c) = chars.next() {
                        if c == '\x1b' {
                            while let Some(&nc) = chars.peek() {
                                chars.next();
                                if nc.is_ascii_alphabetic() {
                                    break;
                                }
                            }
                        } else {
                            clean.push(c);
                        }
                    }
                    assert_eq!(clean.chars().count(), cols, "line width mismatch at {cols}: {clean}");
                }
                if cols < 52 {
                    assert!(frame.contains("Terminal too small"));
                } else if cols >= 80 {
                    assert!(!frame.contains('…'), "unexpected truncation at {cols}:\n{frame}");
                }
            }
        }
    }

    #[test]
    fn test_fresh_digit_replacement_and_reset() {
        let mut state = SetupState::from_config(AppConfig::default());
        assert_eq!(state.jobs, "5");
        state.input_digit('1');
        state.input_digit('2');
        assert_eq!(state.jobs, "12");

        state.reset_selected();
        assert_eq!(state.jobs, "5");

        state.select(1);
        state.input_digit('8');
        state.select(5);
        state.show_progress = false;
        state.reset_all();
        assert_eq!(state.chunks, "16");
        assert!(state.show_progress);
    }

    #[test]
    fn test_context_help_changes_per_item() {
        assert!(!context_help_for(0).contains("Space"));
        assert!(context_help_for(5).contains("Space"));
        assert!(context_help_for(8).contains("Save & Continue"));
    }

    #[test]
    fn test_sgr_mouse_parsing() {
        assert_eq!(parse_sgr_mouse(b"\x1b[<0;25;5M"), Some((0, 25, 5, true)));
        assert_eq!(parse_sgr_mouse(b"\x1b[<0;25;5m"), Some((0, 25, 5, false)));
        assert_eq!(parse_sgr_mouse(b"\x1b[<64;10;8M"), Some((64, 10, 8, true)));
        assert_eq!(parse_sgr_mouse(b"\x1b[A"), None);
    }

    #[test]
    fn test_validation_and_modified_asterisk() {
        let mut state = SetupState::from_config(AppConfig::default());
        assert!(state.all_valid());
        assert!(!state.is_field_modified(0));

        // Modify jobs -> valid + modified
        state.input_digit('8');
        assert!(state.is_field_valid(0));
        assert!(state.is_field_modified(0));

        // Set jobs to 0 -> invalid
        state.select(0);
        state.input_digit('0');
        assert!(!state.is_field_valid(0));
        assert!(!state.all_valid());

        // Set chunks to 99 -> invalid (> 64)
        state.select(1);
        state.input_digit('9');
        state.input_digit('9');
        assert!(!state.is_field_valid(1));

        let frame = render_setup_frame(&mut state, "~/.config/soku/config.toml", 80, 20);
        assert!(frame.contains(" ! "));
        assert!(frame.contains("(invalid)"));
    }

    #[test]
    fn test_arrow_click_hit_test() {
        let mut state = SetupState::from_config(AppConfig::default());
        let frame = render_setup_frame(&mut state, "~/.config/soku/config.toml", 80, 20);
        let row0 = frame.lines().nth(4).unwrap();
        // Strip ANSI to find exact 1-indexed column of '<' and '>'
        let mut clean = String::new();
        let mut chars = row0.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                while let Some(&nc) = chars.peek() {
                    chars.next();
                    if nc.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                clean.push(c);
            }
        }
        let clean_chars: Vec<char> = clean.chars().collect();
        let left_x = (clean_chars.iter().position(|&c| c == '<').unwrap() + 1) as u16;
        let right_x = (clean_chars.iter().rposition(|&c| c == '>').unwrap() + 1) as u16;
        let val_w = "< 5 pkgs >".chars().count();
        assert_eq!(arrow_hit_test(left_x, val_w, 80), Some(-1));
        assert_eq!(arrow_hit_test(right_x, val_w, 80), Some(1));
        assert_eq!(arrow_hit_test(10, val_w, 80), None);
    }

    #[test]
    fn test_setup_scroll_on_short_window() {
        let mut state = SetupState::from_config(AppConfig::default());
        state.select(8); // Save & Continue
        let frame = render_setup_frame(&mut state, "~/.config/soku/config.toml", 80, 12);
        // 12 rows - 9 fixed = 3 body rows -> items 6, 7, 8 should be visible
        assert_eq!(state.scroll_offset, 6);
        assert!(frame.contains("[7-9/9]"));
        assert!(frame.contains("Save & Continue"));
        assert!(!frame.contains("Parallel package downloads"));
    }
}
