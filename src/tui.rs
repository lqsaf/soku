use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

#[derive(Debug, Clone)]
pub struct PauseGate {
    paused: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl Default for PauseGate {
    fn default() -> Self {
        Self::new()
    }
}

impl PauseGate {
    pub fn new() -> Self {
        Self {
            paused: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn toggle(&self) -> bool {
        let was = self.paused.fetch_xor(true, Ordering::SeqCst);
        let now_paused = !was;
        if !now_paused {
            self.notify.notify_waiters();
        }
        now_paused
    }

    pub async fn wait_if_paused(&self) {
        while self.paused.load(Ordering::Acquire) {
            let notified = self.notify.notified();
            if !self.paused.load(Ordering::Acquire) {
                break;
            }
            notified.await;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileStatus {
    Downloading,
    Done,
    Skipped,
    Failed,
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub name: String,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub chunks: usize,
    pub status: FileStatus,
    pub started_at: Instant,
    pub paused_duration: Duration,
    pub speed_samples: VecDeque<(Instant, u64)>,
}

fn compute_rolling_speed(
    samples: &mut VecDeque<(Instant, u64)>,
    now: Instant,
    current_bytes: u64,
) -> f64 {
    samples.push_back((now, current_bytes));
    while samples.len() > 2 {
        if let Some((t, _)) = samples.get(1)
            && now.duration_since(*t) > Duration::from_secs(2) {
                samples.pop_front();
                continue;
            }
        break;
    }
    if let Some((t0, b0)) = samples.front() {
        let dt = now.duration_since(*t0).as_secs_f64();
        if dt > 0.05 && current_bytes >= *b0 {
            return (current_bytes - *b0) as f64 / dt;
        }
    }
    0.0
}

#[derive(Debug)]
struct TuiState {
    total_files: usize,
    completed_files: usize,
    failed_files: usize,
    jobs: usize,
    max_chunks: usize,
    status_msg: Option<String>,
    files: Vec<FileEntry>,
    recent_done: VecDeque<(String, bool, u64)>,
    done_scroll: usize,
    auto_scroll: bool,
    last_recent_slots: usize,
    paused: bool,
    fira_code: bool,
    paused_at: Option<Instant>,
    total_paused_duration: Duration,
    start_time: Instant,
    last_plain_print: Instant,
    speed_samples: VecDeque<(Instant, u64)>,
}

impl TuiState {
    fn set_paused(&mut self, now: Instant, paused: bool) {
        if paused == self.paused {
            return;
        }
        self.paused = paused;
        if paused {
            self.paused_at = Some(now);
        } else if let Some(p_at) = self.paused_at.take() {
            let pause_dt = now.duration_since(p_at);
            self.total_paused_duration += pause_dt;
            for f in &mut self.files {
                if f.status == FileStatus::Downloading {
                    f.paused_duration += pause_dt;
                    for (ts, _) in &mut f.speed_samples {
                        *ts += pause_dt;
                    }
                }
            }
            // Shift rolling speed window forward by pause_dt so pause time isn't counted as 0-byte transfer
            for (ts, _) in &mut self.speed_samples {
                *ts += pause_dt;
            }
        }
    }

    fn effective_elapsed(&self, now: Instant) -> f64 {
        let current_pause = self
            .paused_at
            .map(|p| now.duration_since(p))
            .unwrap_or(Duration::ZERO);
        now.duration_since(self.start_time)
            .saturating_sub(self.total_paused_duration + current_pause)
            .as_secs_f64()
    }
    fn max_done_scroll(&self) -> usize {
        if self.last_recent_slots == 0 {
            self.recent_done.len().saturating_sub(1)
        } else {
            self.recent_done.len().saturating_sub(self.last_recent_slots)
        }
    }

    fn scroll_down(&mut self, lines: usize) {
        let max_s = self.max_done_scroll();
        if max_s == 0 {
            self.done_scroll = 0;
            self.auto_scroll = true;
            return;
        }
        self.done_scroll = (self.done_scroll + lines).min(max_s);
        if self.done_scroll > 0 {
            self.auto_scroll = false;
        }
    }

    fn scroll_up(&mut self, lines: usize) {
        self.done_scroll = self.done_scroll.saturating_sub(lines);
        if self.done_scroll == 0 {
            self.auto_scroll = true;
        }
    }

    fn snap_to_top(&mut self) {
        self.done_scroll = 0;
        self.auto_scroll = true;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderMode {
    FullScreen,
    PlainText,
}

pub struct TuiRenderer {
    state: Arc<Mutex<TuiState>>,
    stop_flag: Arc<AtomicBool>,
    pause_gate: PauseGate,
    mode: RenderMode,
    orig_termios: Option<libc::termios>,
    handle: Option<std::thread::JoinHandle<()>>,
}

static ORIG_TERMIOS: Mutex<Option<libc::termios>> = Mutex::new(None);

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
    (100, 28)
}

fn is_stderr_tty() -> bool {
    unsafe { libc::isatty(libc::STDERR_FILENO) == 1 }
}

extern "C" fn restore_terminal_on_signal(sig: libc::c_int) {
    if let Ok(guard) = ORIG_TERMIOS.try_lock()
        && let Some(orig) = *guard {
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig);
            }
        }
    let seq = b"\x1b[?1006l\x1b[?1000l\x1b[2J\x1b[H\x1b[?25h\x1b[?1049l";
    unsafe {
        libc::write(
            libc::STDERR_FILENO,
            seq.as_ptr() as *const libc::c_void,
            seq.len(),
        );
        libc::_exit(128 + sig);
    }
}

fn install_signal_handlers() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = restore_terminal_on_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
}

fn reset_signal_handlers() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut val = bytes as f64;
    for unit in UNITS {
        if val < 1024.0 || unit == "GiB" {
            if unit == "B" {
                return format!("{bytes} B");
            }
            return format!("{val:.1} {unit}");
        }
        val /= 1024.0;
    }
    format!("{val:.1} GiB")
}

pub fn format_duration(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 || secs > 86400.0 * 7.0 {
        return "--:--".to_string();
    }
    let total = secs as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn pad_visible(s: &str, width: usize) -> String {
    let count = s.chars().count();
    if count >= width {
        truncate_str(s, width)
    } else {
        let mut out = String::with_capacity(s.len() + (width - count));
        out.push_str(s);
        for _ in 0..(width - count) {
            out.push(' ');
        }
        out
    }
}

fn render_spinner(tick: usize, fira_code: bool) -> char {
    if fira_code {
        const FIRA_SPIN: [char; 6] = [
            '\u{EE06}', '\u{EE07}', '\u{EE08}', '\u{EE09}', '\u{EE0A}', '\u{EE0B}',
        ];
        FIRA_SPIN[tick % FIRA_SPIN.len()]
    } else {
        const ASCII_SPIN: [char; 4] = ['|', '/', '-', '\\'];
        ASCII_SPIN[tick % ASCII_SPIN.len()]
    }
}

pub fn render_bar(ratio: f64, width: usize, fira_code: bool) -> String {
    let w = width.max(4);
    let r = ratio.clamp(0.0, 1.0);
    let filled = (r * w as f64).round() as usize;
    let mut out = String::with_capacity((w + 2) * 3);
    if fira_code {
        out.push(if filled > 0 { '\u{EE03}' } else { '\u{EE00}' });
        for i in 0..w {
            out.push(if i < filled { '\u{EE04}' } else { '\u{EE01}' });
        }
        out.push(if filled >= w { '\u{EE05}' } else { '\u{EE02}' });
    } else {
        out.push('[');
        for i in 0..w {
            out.push(if i < filled { '█' } else { '░' });
        }
        out.push(']');
    }
    out
}

fn render_too_small(cols: usize, rows: usize, min_cols: usize, min_rows: usize) -> String {
    if cols < 16 || rows < 5 {
        let msg: String = "Resize".chars().take(cols.max(1)).collect();
        return format!("\x1b[H{msg}");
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

fn render_frame_to_string(
    state: &mut TuiState,
    cols: usize,
    rows: usize,
) -> String {
    const MIN_COLS: usize = 48;
    const MIN_ROWS: usize = 10;
    if cols < MIN_COLS || rows < MIN_ROWS {
        return render_too_small(cols, rows, MIN_COLS, MIN_ROWS);
    }
    let inner = cols.saturating_sub(2);
    let now = Instant::now();

    let total_downloaded: u64 = state.files.iter().map(|f| f.downloaded_bytes).sum();
    let total_known: u64 = state
        .files
        .iter()
        .map(|f| f.total_bytes.max(f.downloaded_bytes))
        .sum();

    let speed_bps = if state.paused {
        0.0
    } else {
        compute_rolling_speed(&mut state.speed_samples, now, total_downloaded)
    };

    let eta = if !state.paused && speed_bps > 1.0 && total_known > total_downloaded {
        (total_known - total_downloaded) as f64 / speed_bps
    } else {
        0.0
    };

    let elapsed = state.effective_elapsed(now);
    let spin_tick = (now.duration_since(state.start_time).as_millis() / 120) as usize;
    let spinner = if state.paused {
        '⏸'
    } else {
        render_spinner(spin_tick, state.fira_code)
    };

    let mut out = String::with_capacity(cols * rows + 256);
    out.push_str("\x1b[H"); // Home cursor

    // Top border
    out.push_str(&format!("╭{}╮\n", "─".repeat(inner)));

    // Header line
    let pause_badge = if state.paused {
        " │ PAUSED (Space/p)"
    } else {
        " │ Space: Pause"
    };
    let header_left = format!(
        " {spinner} soku v{} │ Jobs: {}x │ Chunks: {}x{pause_badge}",
        env!("CARGO_PKG_VERSION"),
        state.jobs,
        state.max_chunks
    );
    let header_right = format!(
        "{}/s │ {} ",
        format_bytes(speed_bps as u64),
        format_duration(elapsed)
    );
    let left_len = header_left.chars().count();
    let right_len = header_right.chars().count();
    let header_line = if left_len + right_len < inner {
        format!(
            "{}{}{}",
            header_left,
            " ".repeat(inner - left_len - right_len),
            header_right
        )
    } else {
        pad_visible(&header_left, inner)
    };
    out.push_str(&format!("│\x1b[1;36m{}\x1b[0m│\n", header_line));
    out.push_str(&format!("├{}┤\n", "─".repeat(inner)));

    // Active downloads area
    let active_indices: Vec<usize> = state
        .files
        .iter()
        .enumerate()
        .filter_map(|(i, f)| if f.status == FileStatus::Downloading { Some(i) } else { None })
        .collect();

    // Reserve: 4 header lines (incl. column header) + 3 footer lines = 7 fixed lines
    let total_body = rows.saturating_sub(7);
    let max_active = state.jobs.max(1);
    let (active_slots, recent_slots) = if total_body >= max_active + 2 {
        (max_active, total_body - max_active - 1)
    } else {
        (total_body, 0)
    };

    // Responsive layout for active download rows:
    // Fixed-width columns with invisible dividers between Package, Chunks, Progress, %, Size, Speed.
    let show_speed = inner >= 78;
    let show_sizes = inner >= 60;
    let show_chunks = inner >= 48;

    let fixed_extra = (if show_chunks { 6 } else { 0 })
        + 3 // " [" + "]" around bar
        + 5 // " 100%"
        + (if show_sizes { 20 } else { 0 })
        + (if show_speed { 12 } else { 0 })
        + 1; // trailing space

    let target_name_w = (inner * 2 / 5).clamp(14, 48);
    let bar_w = inner.saturating_sub(target_name_w + 2 + fixed_extra).clamp(6, 28);
    let right_w = fixed_extra + bar_w;
    let name_w = inner.saturating_sub(right_w + 2);

    // Column header row (invisible column borders)
    let mut col_hdr_right = String::with_capacity(right_w + 4);
    if show_chunks {
        col_hdr_right.push_str("  Chnk");
    }
    col_hdr_right.push_str(&format!(" {}", pad_visible("Progress", bar_w + 2)));
    col_hdr_right.push_str("    %");
    if show_sizes {
        col_hdr_right.push_str(&format!(" {:^19}", "Downloaded"));
    }
    if show_speed {
        col_hdr_right.push_str("       Speed");
    }
    col_hdr_right.push(' ');
    let col_hdr_line = format!(
        " {} {} ",
        pad_visible("Package", name_w),
        pad_visible(&col_hdr_right, right_w).trim_end()
    );
    out.push_str(&format!(
        "│\x1b[2m{}\x1b[0m│\n",
        pad_visible(&col_hdr_line, inner)
    ));

    for idx in 0..active_slots {
        if let Some(&file_idx) = active_indices.get(idx) {
            let f_speed = if state.paused {
                0
            } else {
                let dl = state.files[file_idx].downloaded_bytes;
                compute_rolling_speed(&mut state.files[file_idx].speed_samples, now, dl) as u64
            };
            let fp = &state.files[file_idx];
            let ratio = if fp.total_bytes > 0 {
                fp.downloaded_bytes as f64 / fp.total_bytes as f64
            } else {
                0.0
            };

            let mut right = String::with_capacity(right_w + 8);
            if show_chunks {
                right.push_str(&format!(" [{:>2}x]", fp.chunks));
            }
            right.push(' ');
            right.push_str(&render_bar(ratio, bar_w, state.fira_code));
            right.push_str(&format!(" {:>3}%", (ratio * 100.0).round() as u64));
            if show_sizes {
                let dl_s = format_bytes(fp.downloaded_bytes);
                let tot_s = if fp.total_bytes > 0 {
                    format_bytes(fp.total_bytes)
                } else {
                    "?".to_string()
                };
                right.push_str(&format!(" {:>9}/{:<9}", dl_s, tot_s));
            }
            if show_speed {
                let sp_s = format!("{}/s", format_bytes(f_speed));
                right.push_str(&format!(" {:>11}", sp_s));
            }
            right.push(' ');

            let name_str = pad_visible(&fp.name, name_w);
            let right_str = pad_visible(&right, right_w);
            out.push_str(&format!(
                "│ \x1b[1;37m{name_str}\x1b[0m \x1b[36m{right_str}\x1b[0m│\n"
            ));
        } else if idx == 0 && active_indices.is_empty() {
            let text = state
                .status_msg
                .as_deref()
                .unwrap_or("Waiting / preparing downloads…");
            let msg = pad_visible(&format!(" {spinner} {text}"), inner);
            out.push_str(&format!("│\x1b[33m{msg}\x1b[0m│\n"));
        } else {
            out.push_str(&format!("│{}│\n", " ".repeat(inner)));
        }
    }

    state.last_recent_slots = recent_slots;
    if state.auto_scroll {
        state.done_scroll = 0;
    } else {
        let max_s = state.max_done_scroll();
        if state.done_scroll > max_s {
            state.done_scroll = max_s;
        }
    }

    if recent_slots > 0 {
        let sep_label = if state.recent_done.is_empty() {
            String::new()
        } else if state.auto_scroll {
            format!("─ Completed ({}) [AUTO] ", state.recent_done.len())
        } else {
            format!(
                "─ Completed ({}) [+{}, PgUp=Top] ",
                state.recent_done.len(),
                state.done_scroll
            )
        };
        let sep_w = sep_label.chars().count();
        if sep_w > 0 && sep_w < inner {
            out.push_str(&format!(
                "├{}{}┤\n",
                sep_label,
                "─".repeat(inner - sep_w)
            ));
        } else {
            out.push_str(&format!("├{}┤\n", "─".repeat(inner)));
        }

        for slot in 0..recent_slots {
            let idx_from_top = state.done_scroll + slot;
            if let Some((name, ok, sz)) = state.recent_done.iter().rev().nth(idx_from_top) {
                let icon = if *ok { "✓" } else { "✗" };
                let color = if *ok { "\x1b[32m" } else { "\x1b[31m" };
                let line = format!(" {icon} {name} ({})", format_bytes(*sz));
                out.push_str(&format!("│{color}{}\x1b[0m│\n", pad_visible(&line, inner)));
            } else if slot == 0 && state.recent_done.is_empty() {
                let msg = pad_visible(" Completed downloads will appear here…", inner);
                out.push_str(&format!("│\x1b[2m{msg}\x1b[0m│\n"));
            } else {
                out.push_str(&format!("│{}│\n", " ".repeat(inner)));
            }
        }
    }

    // Footer: overall progress
    out.push_str(&format!("├{}┤\n", "─".repeat(inner)));
    let overall_ratio = if total_known > 0 {
        total_downloaded as f64 / total_known as f64
    } else {
        (state.completed_files + state.failed_files) as f64 / state.total_files.max(1) as f64
    };
    let done_cnt = state.completed_files + state.failed_files;
    let pct_val = (overall_ratio * 100.0).round() as u64;
    let eta_or_pause = if state.paused {
        "PAUSED".to_string()
    } else {
        format!("ETA {}", format_duration(eta))
    };
    let stats_str = if inner >= 66 {
        format!(
            " {:>3}% │ {}/{} files │ {}/{} │ {} ",
            pct_val,
            done_cnt,
            state.total_files,
            format_bytes(total_downloaded),
            format_bytes(total_known),
            eta_or_pause,
        )
    } else if inner >= 44 {
        format!(
            " {:>3}% │ {}/{} │ {}/{} ",
            pct_val,
            done_cnt,
            state.total_files,
            format_bytes(total_downloaded),
            format_bytes(total_known),
        )
    } else {
        format!(" {:>3}% │ {}/{} ", pct_val, done_cnt, state.total_files)
    };
    let stats_w = stats_str.chars().count();
    let overall_bar_w = inner.saturating_sub(stats_w + 4).clamp(4, 32);
    let overall_bar = if inner >= stats_w + 8 {
        format!(" {}", render_bar(overall_ratio, overall_bar_w, state.fira_code))
    } else {
        String::new()
    };
    let footer_line = pad_visible(&format!("{overall_bar}{stats_str}"), inner);
    out.push_str(&format!("│\x1b[1;32m{footer_line}\x1b[0m│\n"));
    out.push_str(&format!("╰{}╯", "─".repeat(inner)));

    out
}

fn parse_sgr_mouse_wheel(bytes: &[u8]) -> Option<u16> {
    if !bytes.starts_with(b"\x1b[<") || !bytes.ends_with(b"M") {
        return None;
    }
    let inner = std::str::from_utf8(&bytes[3..bytes.len() - 1]).ok()?;
    let btn: u16 = inner.split(';').next()?.parse().ok()?;
    Some(btn)
}

impl TuiRenderer {
    pub fn start(
        total_files: usize,
        jobs: usize,
        max_chunks: usize,
        enabled: bool,
        fira_code: bool,
    ) -> Self {
        let is_tty = enabled && is_stderr_tty();
        let state = Arc::new(Mutex::new(TuiState {
            total_files: total_files.max(1),
            completed_files: 0,
            failed_files: 0,
            jobs,
            max_chunks,
            status_msg: None,
            files: Vec::new(),
            recent_done: VecDeque::with_capacity(256),
            done_scroll: 0,
            auto_scroll: true,
            last_recent_slots: 0,
            paused: false,
            fira_code,
            paused_at: None,
            total_paused_duration: Duration::ZERO,
            start_time: Instant::now(),
            last_plain_print: Instant::now(),
            speed_samples: VecDeque::from([(Instant::now(), 0)]),
        }));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let pause_gate = PauseGate::new();

        if !is_tty {
            return Self {
                state,
                stop_flag,
                pause_gate,
                mode: RenderMode::PlainText,
                orig_termios: None,
                handle: None,
            };
        }

        // Put stdin into non-canonical mode (keep ISIG so Ctrl+C triggers SIGINT)
        let mut orig_termios: Option<libc::termios> = None;
        unsafe {
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::isatty(libc::STDIN_FILENO) == 1
                && libc::tcgetattr(libc::STDIN_FILENO, &mut orig) == 0
            {
                orig_termios = Some(orig);
                if let Ok(mut g) = ORIG_TERMIOS.lock() {
                    *g = Some(orig);
                }
                let mut raw = orig;
                raw.c_lflag &= !(libc::ECHO | libc::ICANON);
                raw.c_cc[libc::VMIN] = 0;
                raw.c_cc[libc::VTIME] = 0;
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw);
            }
        }

        // Enter alternate screen, hide cursor, enable SGR mouse tracking
        install_signal_handlers();
        let mut err = io::stderr();
        let _ = err.write_all(b"\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1006h\x1b[2J\x1b[H");
        let _ = err.flush();

        let state_c = Arc::clone(&state);
        let stop_c = Arc::clone(&stop_flag);
        let gate_c = pause_gate.clone();
        let has_stdin_tty = orig_termios.is_some();
        let handle = std::thread::spawn(move || {
            let mut last_size = (0usize, 0usize);
            let mut buf = [0u8; 32];
            while !stop_c.load(Ordering::Relaxed) {
                let (cols, rows) = get_terminal_size();
                let mut err = io::stderr();
                if last_size != (0, 0) && last_size != (cols, rows) {
                    let _ = err.write_all(b"\x1b[2J");
                }
                last_size = (cols, rows);
                let frame = {
                    let mut st = state_c.lock().unwrap();
                    render_frame_to_string(&mut st, cols, rows)
                };
                let _ = err.write_all(frame.as_bytes());
                let _ = err.flush();

                if has_stdin_tty {
                    let mut pfd = libc::pollfd {
                        fd: libc::STDIN_FILENO,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let pr = unsafe { libc::poll(&mut pfd, 1, 60) };
                    if pr > 0 {
                        let n = unsafe {
                            libc::read(
                                libc::STDIN_FILENO,
                                buf.as_mut_ptr() as *mut libc::c_void,
                                buf.len(),
                            )
                        };
                        if n > 0 {
                            let b = &buf[..n as usize];
                            let mut st = state_c.lock().unwrap();
                            if let Some(btn) = parse_sgr_mouse_wheel(b) {
                                match btn {
                                    64 => st.scroll_up(1),
                                    65 => st.scroll_down(1),
                                    _ => {}
                                }
                            } else {
                                match b {
                                    // Up / k
                                    [27, b'[', b'A'] | [b'k'] => st.scroll_up(1),
                                    // Down / j
                                    [27, b'[', b'B'] | [b'j'] => st.scroll_down(1),
                                    // PageDown
                                    [27, b'[', b'6', b'~'] => {
                                        let step = st.last_recent_slots.max(3);
                                        st.scroll_down(step);
                                    }
                                    // PageUp / Home -> snap back to top (auto-scroll)
                                    [27, b'[', b'5', b'~']
                                    | [27, b'[', b'H']
                                    | [27, b'[', b'1', b'~']
                                    | [b'g'] => st.snap_to_top(),
                                    // Space / p / P -> toggle pause
                                    [b' '] | [b'p'] | [b'P'] => {
                                        let now_paused = gate_c.toggle();
                                        st.set_paused(Instant::now(), now_paused);
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(60));
                }
            }
        });

        Self {
            state,
            stop_flag,
            pause_gate,
            mode: RenderMode::FullScreen,
            orig_termios,
            handle: Some(handle),
        }
    }

    pub async fn wait_if_paused(&self) {
        self.pause_gate.wait_if_paused().await;
    }

    pub fn set_status(&self, msg: Option<String>) {
        if self.mode == RenderMode::PlainText
            && let Some(ref m) = msg {
                eprintln!(":: {m}");
            }
        let mut st = self.state.lock().unwrap();
        st.status_msg = msg;
    }

    pub fn set_total_files(&self, total: usize) {
        let mut st = self.state.lock().unwrap();
        st.total_files = total.max(1);
    }

    pub fn register_file(&self, name: String, total_bytes: u64, chunks: usize) -> usize {
        let mut st = self.state.lock().unwrap();
        let idx = st.files.len();
        let now = Instant::now();
        st.files.push(FileEntry {
            name,
            total_bytes,
            downloaded_bytes: 0,
            chunks,
            status: FileStatus::Downloading,
            started_at: now,
            paused_duration: Duration::ZERO,
            speed_samples: VecDeque::from([(now, 0)]),
        });
        idx
    }

    pub fn add_bytes(&self, idx: usize, delta: u64) {
        if delta == 0 {
            return;
        }
        let plain_progress = {
            let mut st = self.state.lock().unwrap();
            if let Some(f) = st.files.get_mut(idx) {
                f.downloaded_bytes += delta;
            }
            if self.mode == RenderMode::PlainText && st.last_plain_print.elapsed() >= Duration::from_millis(200) {
                st.last_plain_print = Instant::now();
                let now = Instant::now();
                if let Some(f) = st.files.get(idx).cloned() {
                    let dl = f.downloaded_bytes;
                    let tot = f.total_bytes;
                    let pct = (dl * 100).checked_div(tot).unwrap_or(0).min(100);
                    let speed = if let Some(fm) = st.files.get_mut(idx) {
                        compute_rolling_speed(&mut fm.speed_samples, now, dl) as u64
                    } else {
                        0
                    };
                    Some(format!(
                        "\r[{}%] {} ({}x) {}/{} ({}/s)   ",
                        pct,
                        f.name,
                        f.chunks,
                        format_bytes(dl),
                        if tot > 0 { format_bytes(tot) } else { "?".to_string() },
                        format_bytes(speed)
                    ))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(line) = plain_progress {
            let mut err = io::stderr();
            let _ = err.write_all(line.as_bytes());
            let _ = err.flush();
        }
    }

    pub fn reset_file(&self, idx: usize) {
        let mut st = self.state.lock().unwrap();
        if let Some(f) = st.files.get_mut(idx) {
            f.downloaded_bytes = 0;
        }
    }

    pub fn finish_file(&self, idx: usize, ok: bool, skipped: bool) {
        let plain_line = {
            let mut st = self.state.lock().unwrap();
            let mut entry_info = None;
            let mut chunks_used = 1usize;
            let mut started_at = Instant::now();
            if let Some(f) = st.files.get_mut(idx) {
                if skipped {
                    f.status = FileStatus::Skipped;
                } else if ok {
                    f.status = FileStatus::Done;
                    if f.total_bytes > 0 {
                        f.downloaded_bytes = f.total_bytes;
                    }
                } else {
                    f.status = FileStatus::Failed;
                }
                chunks_used = f.chunks;
                started_at = f.started_at;
                entry_info = Some((f.name.clone(), f.downloaded_bytes));
            }
            if ok || skipped {
                st.completed_files += 1;
            } else {
                st.failed_files += 1;
            }
            let done_num = st.completed_files + st.failed_files;
            let total_num = st.total_files;
            if let Some((name, sz)) = entry_info {
                if !skipped {
                    st.recent_done.push_back((name.clone(), ok, sz));
                    if st.recent_done.len() > 256 {
                        st.recent_done.pop_front();
                    }
                    if !st.auto_scroll {
                        st.done_scroll = st.done_scroll.saturating_add(1).min(st.max_done_scroll());
                    }
                    if self.mode == RenderMode::PlainText {
                        let elapsed = started_at.elapsed().as_secs_f64().max(0.001);
                        let rate = format_bytes((sz as f64 / elapsed) as u64);
                        let tag = if ok { "OK" } else { "FAIL" };
                        Some(format!(
                            "[{done_num}/{total_num}] {name} ({}, {chunks_used}x) {tag} ({rate}/s)",
                            format_bytes(sz)
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some(line) = plain_line {
            eprintln!("\r{line}                              ");
        }
    }
}

impl Drop for TuiRenderer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        if self.mode == RenderMode::FullScreen {
            if let Some(orig) = self.orig_termios {
                unsafe {
                    libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig);
                }
            }
            if let Ok(mut g) = ORIG_TERMIOS.lock() {
                *g = None;
            }
            let mut err = io::stderr();
            let _ = err.write_all(b"\x1b[?1006l\x1b[?1000l\x1b[2J\x1b[H\x1b[?25h\x1b[?1049l");
            let _ = err.flush();
            reset_signal_handlers();
        } else {
            let st = self.state.lock().unwrap();
            let downloaded_count = st.recent_done.len();
            if downloaded_count > 0 {
                let total_bytes: u64 = st.files.iter().map(|f| f.downloaded_bytes).sum();
                let elapsed = st.start_time.elapsed().as_secs_f64().max(0.001);
                let rate = format_bytes((total_bytes as f64 / elapsed) as u64);
                eprintln!(
                    "soku: {}/{} files completed ({} in {:.1}s, {rate}/s)",
                    st.completed_files, st.total_files, format_bytes(total_bytes), elapsed
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip_ansi(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                while let Some(&nc) = chars.peek() {
                    chars.next();
                    if nc.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn test_tui_fixed_column_alignment_across_widths() {
        let mut state = TuiState {
            total_files: 3,
            completed_files: 0,
            failed_files: 0,
            jobs: 5,
            max_chunks: 16,
            status_msg: None,
            files: vec![
                FileEntry {
                    name: "android-tools-37.0.1-3-x86_64.pkg.tar.zst".into(),
                    total_bytes: 2_900_000,
                    downloaded_bytes: 2_500_000,
                    chunks: 5,
                    status: FileStatus::Downloading,
                    started_at: Instant::now() - Duration::from_secs(1),
                    paused_duration: Duration::ZERO,
                    speed_samples: VecDeque::new(),
                },
                FileEntry {
                    name: "kcpuid-7.4-1-x86_64.pkg.tar.zst.sig".into(),
                    total_bytes: 566,
                    downloaded_bytes: 0,
                    chunks: 1,
                    status: FileStatus::Downloading,
                    started_at: Instant::now() - Duration::from_secs(1),
                    paused_duration: Duration::ZERO,
                    speed_samples: VecDeque::new(),
                },
                FileEntry {
                    name: "git-2.98.0-1-x86_64.pkg.tar.zst".into(),
                    total_bytes: 7_600_000,
                    downloaded_bytes: 7_500_000,
                    chunks: 15,
                    status: FileStatus::Downloading,
                    started_at: Instant::now() - Duration::from_secs(1),
                    paused_duration: Duration::ZERO,
                    speed_samples: VecDeque::new(),
                },
            ],
            recent_done: VecDeque::new(),
            done_scroll: 0,
            auto_scroll: true,
            last_recent_slots: 4,
            paused: false,
            fira_code: false,
            paused_at: None,
            total_paused_duration: Duration::ZERO,
            start_time: Instant::now() - Duration::from_secs(2),
            last_plain_print: Instant::now(),
            speed_samples: VecDeque::from([(Instant::now() - Duration::from_secs(1), 0)]),
        };

        for cols in [30, 48, 54, 68, 90, 130] {
            let frame = strip_ansi(&render_frame_to_string(&mut state, cols, 20));
            let lines: Vec<&str> = frame.lines().collect();
            assert_eq!(lines.len(), 20, "frame height mismatch at cols={cols}");
            for line in &lines {
                assert_eq!(
                    line.chars().count(),
                    cols,
                    "line width mismatch at cols={cols}: {line}"
                );
            }
            if cols < 48 {
                assert!(frame.contains("Terminal too small"));
                continue;
            }
            // Active download rows start at line index 4..7 (after column header); verify '[' aligns identically.
            let bracket_cols: Vec<usize> = lines[4..7]
                .iter()
                .map(|l| l.chars().position(|c| c == '[').unwrap())
                .collect();
            assert!(
                bracket_cols.windows(2).all(|w| w[0] == w[1]),
                "misaligned download column at cols={cols}: {bracket_cols:?}"
            );
        }
    }

    #[test]
    fn test_completed_scroll_and_pageup_snap() {
        let mut st = TuiState {
            total_files: 10,
            completed_files: 6,
            failed_files: 0,
            jobs: 5,
            max_chunks: 16,
            status_msg: None,
            files: Vec::new(),
            recent_done: (0..6).map(|i| (format!("pkg-{i}"), true, 100)).collect(),
            done_scroll: 0,
            auto_scroll: true,
            last_recent_slots: 3,
            paused: false,
            fira_code: false,
            paused_at: None,
            total_paused_duration: Duration::ZERO,
            start_time: Instant::now(),
            last_plain_print: Instant::now(),
            speed_samples: VecDeque::from([(Instant::now(), 0)]),
        };

        assert!(st.auto_scroll);
        st.scroll_down(2);
        assert_eq!(st.done_scroll, 2);
        assert!(!st.auto_scroll);

        // PageUp snaps back to top and re-enables auto_scroll
        st.snap_to_top();
        assert_eq!(st.done_scroll, 0);
        assert!(st.auto_scroll);
    }

    #[tokio::test]
    async fn test_pause_gate_toggle() {
        let gate = PauseGate::new();
        assert!(!gate.is_paused());
        assert!(gate.toggle());
        assert!(gate.is_paused());
        assert!(!gate.toggle());
        assert!(!gate.is_paused());
        gate.wait_if_paused().await;
    }

    #[test]
    fn test_pause_freezes_elapsed_and_resumes_cleanly() {
        let t0 = Instant::now();
        let mut st = TuiState {
            total_files: 1,
            completed_files: 0,
            failed_files: 0,
            jobs: 5,
            max_chunks: 16,
            status_msg: None,
            files: vec![FileEntry {
                name: "pkg".into(),
                total_bytes: 1000,
                downloaded_bytes: 500,
                chunks: 4,
                status: FileStatus::Downloading,
                started_at: t0,
                paused_duration: Duration::ZERO,
                speed_samples: VecDeque::from([(t0, 0)]),
            }],
            recent_done: VecDeque::new(),
            done_scroll: 0,
            auto_scroll: true,
            last_recent_slots: 3,
            paused: false,
            fira_code: false,
            paused_at: None,
            total_paused_duration: Duration::ZERO,
            start_time: t0,
            last_plain_print: t0,
            speed_samples: VecDeque::from([(t0, 0)]),
        };

        let t1 = t0 + Duration::from_secs(2);
        st.set_paused(t1, true);
        let t2 = t1 + Duration::from_secs(10);
        // While paused for 10s, effective elapsed stays at 2s
        assert!((st.effective_elapsed(t2) - 2.0).abs() < 0.01);

        st.set_paused(t2, false);
        assert!((st.effective_elapsed(t2) - 2.0).abs() < 0.01);
    }

    #[test]
    fn test_fira_code_progress_bar_glyphs() {
        let empty = render_bar(0.0, 4, true);
        assert_eq!(empty, "\u{EE00}\u{EE01}\u{EE01}\u{EE01}\u{EE01}\u{EE02}");
        let half = render_bar(0.5, 4, true);
        assert_eq!(half, "\u{EE03}\u{EE04}\u{EE04}\u{EE01}\u{EE01}\u{EE02}");
        let full = render_bar(1.0, 4, true);
        assert_eq!(full, "\u{EE03}\u{EE04}\u{EE04}\u{EE04}\u{EE04}\u{EE05}");
    }

    #[test]
    fn test_fira_code_spinner_glyphs() {
        let frames: Vec<char> = (0..6).map(|t| render_spinner(t, true)).collect();
        assert_eq!(
            frames,
            vec!['\u{EE06}', '\u{EE07}', '\u{EE08}', '\u{EE09}', '\u{EE0A}', '\u{EE0B}']
        );
        assert_eq!(render_spinner(6, true), '\u{EE06}');
    }
}
