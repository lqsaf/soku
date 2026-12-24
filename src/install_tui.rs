use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io::{self, Write};
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                while let Some(&nc) = chars.peek() {
                    chars.next();
                    if ('@'..='~').contains(&nc) {
                        break;
                    }
                }
            } else if chars.peek() == Some(&']') {
                chars.next();
                while let Some(&nc) = chars.peek() {
                    chars.next();
                    if nc == '\x07' {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn visible_len(s: &str) -> usize {
    let mut count = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            while let Some(&nc) = chars.peek() {
                chars.next();
                if ('@'..='~').contains(&nc) {
                    break;
                }
            }
        } else {
            count += 1;
        }
    }
    count
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectedPrompt {
    None,
    YesNo { question: String, default_yes: bool },
    Password { label: String },
    TextInput { prompt: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TextPos {
    line: usize,
    col: usize,
}

#[derive(Debug)]
struct InstallState {
    lines: Vec<String>,
    current_line: String,
    cr_pending: bool,
    scroll_offset: usize,
    auto_scroll: bool,
    last_log_rows: usize,
    last_total_visual: usize,
    focused_line: Option<usize>,
    prompt: DetectedPrompt,
    yes_selected: bool,
    input_buf: String,
    finished: bool,
    exit_code: i32,
    package_count: usize,
    revision: u64,
    selection: Option<(TextPos, TextPos)>,
    dragging: bool,
    drag_edge: Option<isize>,
    drag_col: usize,
    copied_notice: Option<String>,
    expanded_pkgs: HashSet<String>,
    pkg_info_cache: HashMap<String, Vec<String>>,
    current_pkg: Option<String>,
    current_stage: String,
    stage_progress: Option<(usize, usize)>,
    dl_total_crates: Option<usize>,
    dl_done_crates: usize,
    fira_code: bool,
}

impl InstallState {
    fn new(fira_code: bool) -> Self {
        Self {
            lines: Vec::new(),
            current_line: String::new(),
            cr_pending: false,
            scroll_offset: 0,
            auto_scroll: true,
            last_log_rows: 10,
            last_total_visual: 0,
            focused_line: None,
            prompt: DetectedPrompt::None,
            yes_selected: true,
            input_buf: String::new(),
            finished: false,
            exit_code: 0,
            package_count: 0,
            revision: 1,
            selection: None,
            dragging: false,
            drag_edge: None,
            drag_col: 0,
            copied_notice: None,
            expanded_pkgs: HashSet::new(),
            pkg_info_cache: HashMap::new(),
            current_pkg: None,
            current_stage: "Starting…".to_string(),
            stage_progress: None,
            dl_total_crates: None,
            dl_done_crates: 0,
            fira_code,
        }
    }

    fn toggle_package(&mut self, pkg_token: &str) {
        if self.expanded_pkgs.contains(pkg_token) {
            self.expanded_pkgs.remove(pkg_token);
        } else {
            if !self.pkg_info_cache.contains_key(pkg_token) {
                let info = fetch_package_details(pkg_token);
                self.pkg_info_cache.insert(pkg_token.to_string(), info);
            }
            self.expanded_pkgs.insert(pkg_token.to_string());
        }
        self.revision = self.revision.wrapping_add(1);
    }

    fn push_bytes(&mut self, data: &[u8]) {
        let text = String::from_utf8_lossy(data);
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\x1b' => {
                    if chars.peek() == Some(&'[') {
                        chars.next();
                        let mut params = String::new();
                        let mut final_ch = '\0';
                        while let Some(&nc) = chars.peek() {
                            chars.next();
                            if ('@'..='~').contains(&nc) {
                                final_ch = nc;
                                break;
                            }
                            params.push(nc);
                        }
                        if final_ch == 'A' {
                            let n: usize = params.trim().parse().unwrap_or(1).max(1);
                            let new_len = self.lines.len().saturating_sub(n);
                            self.lines.truncate(new_len);
                            self.current_line.clear();
                            self.cr_pending = false;
                        } else if final_ch == 'K' {
                            if params.trim() == "2" || self.cr_pending {
                                self.current_line.clear();
                                self.cr_pending = false;
                            }
                        } else if final_ch == 'm' {
                            // Clear deferred CR line BEFORE pushing new SGR color codes!
                            if self.cr_pending {
                                self.current_line.clear();
                                self.cr_pending = false;
                            }
                            self.current_line.push_str("\x1b[");
                            self.current_line.push_str(&params);
                            self.current_line.push('m');
                        }
                    } else if chars.peek() == Some(&']') {
                        chars.next();
                        while let Some(&nc) = chars.peek() {
                            chars.next();
                            if nc == '\x07' {
                                break;
                            }
                        }
                    } else if matches!(chars.peek(), Some(&'(') | Some(&')')) {
                        chars.next();
                        chars.next();
                    }
                }
                '\r' => {
                    if chars.peek() != Some(&'\n') {
                        let cur = strip_ansi(&self.current_line);
                        if !cur.trim().is_empty() {
                            self.update_stage_from_line(&cur);
                        }
                        // Defer clearing until the next printable character arrives, so lines
                        // ending in '\r' (like cargo's Fetch progress) stay visible!
                        self.cr_pending = true;
                    }
                }
                '\n' => {
                    self.cr_pending = false;
                    let completed = std::mem::take(&mut self.current_line);
                    let plain = strip_ansi(&completed);
                    self.update_stage_from_line(&plain);
                    if let Some(rest) = plain.trim().strip_prefix("Packages (")
                        && let Some(end) = rest.find(')')
                            && let Ok(n) = rest[..end].parse::<usize>() {
                                self.package_count = n;
                            }
                    let is_blank = plain.trim().is_empty();
                    let prev_blank = self
                        .lines
                        .last()
                        .is_some_and(|l| strip_ansi(l).trim().is_empty());
                    if !(is_blank && prev_blank) {
                        self.lines.push(completed);
                        if self.lines.len() > 5000 {
                            self.lines.remove(0);
                        }
                    }
                }
                '\x08' => {
                    self.current_line.pop();
                }
                '\t' => {
                    if self.cr_pending {
                        self.current_line.clear();
                        self.cr_pending = false;
                    }
                    let cur_len = visible_len(&self.current_line);
                    let spaces = 4 - (cur_len % 4);
                    for _ in 0..spaces {
                        self.current_line.push(' ');
                    }
                }
                ch if !ch.is_control() => {
                    if self.cr_pending {
                        self.current_line.clear();
                        self.cr_pending = false;
                    }
                    self.current_line.push(ch);
                }
                _ => {}
            }
        }
        let cur = strip_ansi(&self.current_line);
        if !cur.trim().is_empty() {
            self.update_stage_from_line(&cur);
        }
        self.refresh_prompt();
        self.revision = self.revision.wrapping_add(1);
    }

    fn update_stage_from_line(&mut self, line: &str) {
        let t = line.trim();
        if t.is_empty() {
            return;
        }
        if let Some(rest) = t.strip_prefix("==> Making package:") {
            let pkg = rest.split('(').next().unwrap_or(rest).trim();
            if !pkg.is_empty() {
                self.current_pkg = Some(pkg.to_string());
                self.current_stage = "Building / Preparing".to_string();
                self.stage_progress = None;
                self.dl_total_crates = None;
                self.dl_done_crates = 0;
            }
        } else if let Some(rest) = t.strip_prefix("Downloading ") {
            // e.g. "Downloading 23 crates, remaining bytes: 7.3MiB" (23 = remaining!)
            if let Some(cnt_str) = rest.split_whitespace().next()
                && let Ok(remaining) = cnt_str.parse::<usize>()
                    && rest.contains("crate") && remaining > 0 {
                        let tot = self
                            .dl_total_crates
                            .map(|prev| prev.max(remaining))
                            .unwrap_or(remaining);
                        self.dl_total_crates = Some(tot);
                        // Sync completed count directly from cargo's remaining count
                        self.dl_done_crates = tot.saturating_sub(remaining);
                        self.stage_progress = Some((self.dl_done_crates, tot));
                        self.current_stage = t.to_string();
                    }
        } else if t.starts_with("Downloaded ") {
            self.dl_done_crates += 1;
            if let Some(tot) = self.dl_total_crates {
                // Keep at most tot - 1 until cargo actually finishes downloading and moves to Building
                let capped = self.dl_done_crates.min(tot.saturating_sub(1));
                self.stage_progress = Some((capped, tot));
            }
            self.current_stage = t.to_string();
        } else if let Some(rest) = t.strip_prefix("==> ") {
            let stage = rest.trim_end_matches("...").trim();
            if !stage.is_empty() {
                self.current_stage = stage.to_string();
            }
        } else if let Some(rest) = t.strip_prefix(":: ") {
            let stage = rest.trim_end_matches("...").trim();
            if !stage.is_empty() {
                self.current_stage = stage.to_string();
                if stage.contains("hooks") || stage.contains("Processing") {
                    self.stage_progress = None;
                }
            }
        } else if (t.starts_with("Building [")
            || t.starts_with("Fetching [")
            || t.starts_with("Downloading ["))
            && t.contains(']')
        {
            if let Some(close) = t.find(']') {
                let after_bracket = t[close + 1..].trim();
                let first_tok = after_bracket
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches(':');
                if let Some((a, b)) = first_tok.split_once('/')
                    && let (Ok(cur), Ok(tot)) = (a.parse::<usize>(), b.parse::<usize>())
                        && tot > 0 {
                            self.stage_progress = Some((cur.min(tot), tot));
                            self.current_stage = t.to_string();
                        }
            }
        } else if t.starts_with('(') || t.starts_with('[') {
            let close_ch = if t.starts_with('(') { ')' } else { ']' };
            if let Some(close) = t.find(close_ch) {
                let inside = &t[1..close];
                if let Some((a, b)) = inside.split_once('/') {
                    if let (Ok(cur), Ok(tot)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>())
                        && tot > 0 {
                            self.stage_progress = Some((cur.min(tot), tot));
                            let after = t[close + 1..].trim();
                            if !after.is_empty() {
                                self.current_stage = after.trim_end_matches("...").to_string();
                            }
                        }
                } else if let Some(pct_s) = inside.strip_suffix('%')
                    && let Ok(pct) = pct_s.trim().parse::<usize>() {
                        self.stage_progress = Some((pct.min(100), 100));
                        let after = t[close + 1..].trim();
                        if !after.is_empty() {
                            self.current_stage = after.trim_end_matches("...").to_string();
                        }
                    }
            }
        } else if let Some(pct_idx) = t.find('%') {
            // e.g. cargo: "Fetch [====>   ]  20.87%, 4.57MiB/s"
            let before = t[..pct_idx].trim_end();
            let num_str: String = before
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if let Ok(pct_f) = num_str.parse::<f64>() {
                let pct = (pct_f.round() as usize).min(100);
                self.stage_progress = Some((pct, 100));
                self.current_stage = t.to_string();
            }
        }
    }

    fn refresh_prompt(&mut self) {
        let cur_plain = strip_ansi(&self.current_line);
        let candidate = if !cur_plain.trim().is_empty() {
            cur_plain
        } else {
            self.lines
                .iter()
                .rev()
                .map(|l| strip_ansi(l))
                .find(|l| !l.trim().is_empty())
                .unwrap_or_default()
        };

        let detected = detect_prompt(candidate.trim());
        if detected != self.prompt {
            if let DetectedPrompt::YesNo { default_yes, .. } = detected {
                self.yes_selected = default_yes;
            }
            self.input_buf.clear();
            self.prompt = detected;
        }
    }

    fn max_scroll(&self) -> usize {
        self.last_total_visual
            .saturating_sub(self.last_log_rows.max(1))
    }

    fn scroll_up(&mut self, n: usize) {
        if self.auto_scroll {
            self.scroll_offset = self.max_scroll();
        }
        self.scroll_offset = self.scroll_offset.saturating_sub(n);
        self.auto_scroll = false;
    }

    fn scroll_down(&mut self, n: usize) {
        let max_s = self.max_scroll();
        self.scroll_offset = (self.scroll_offset + n).min(max_s);
        if self.scroll_offset >= max_s {
            self.auto_scroll = true;
        }
    }

    fn move_focus(&mut self, delta: isize, cols: usize) {
        let visual = build_visual_lines(self, cols);
        let pkg_indices: Vec<usize> = visual
            .iter()
            .enumerate()
            .filter_map(|(i, v)| v.pkg_token.as_ref().map(|_| i))
            .collect();

        if pkg_indices.is_empty() {
            self.focused_line = None;
            if delta < 0 {
                self.scroll_up((-delta) as usize);
            } else {
                self.scroll_down(delta as usize);
            }
            return;
        }

        let target = match self.focused_line {
            None => {
                if delta < 0 {
                    *pkg_indices.last().unwrap()
                } else {
                    pkg_indices[0]
                }
            }
            Some(cur) => {
                if delta < 0 {
                    pkg_indices
                        .iter()
                        .rev()
                        .copied()
                        .find(|&idx| idx < cur)
                        .unwrap_or(cur)
                } else {
                    pkg_indices
                        .iter()
                        .copied()
                        .find(|&idx| idx > cur)
                        .unwrap_or(cur)
                }
            }
        };

        self.focused_line = Some(target);
        let log_rows = self.last_log_rows.max(1);
        self.last_total_visual = visual.len();
        if self.auto_scroll {
            self.scroll_offset = self.max_scroll();
        }
        if target < self.scroll_offset {
            self.scroll_offset = target;
            self.auto_scroll = false;
        } else if target >= self.scroll_offset + log_rows {
            self.scroll_offset = target + 1 - log_rows;
            if self.scroll_offset >= self.max_scroll() {
                self.auto_scroll = true;
            }
        } else if self.auto_scroll && target < self.max_scroll() {
            self.auto_scroll = false;
        }
    }

    fn snap_to_bottom(&mut self) {
        self.scroll_offset = self.max_scroll();
        self.auto_scroll = true;
    }

    fn clear_for_next_phase(&mut self) {
        self.lines.clear();
        self.current_line.clear();
        self.scroll_offset = 0;
        self.auto_scroll = true;
        self.last_total_visual = 0;
        self.focused_line = None;
        self.selection = None;
        self.dragging = false;
        self.package_count = 0;
    }
}

pub fn detect_prompt(line: &str) -> DetectedPrompt {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return DetectedPrompt::None;
    }
    let lower = trimmed.to_ascii_lowercase();

    if lower.contains("password") && trimmed.ends_with(':') {
        return DetectedPrompt::Password {
            label: trimmed.to_string(),
        };
    }

    if lower.ends_with("[y/n]") || lower.ends_with("[y/n]:") {
        let default_yes = trimmed.contains("[Y/n]");
        return DetectedPrompt::YesNo {
            question: trimmed.to_string(),
            default_yes,
        };
    }

    if (lower.contains("enter a number")
        || lower.contains("enter a selection")
        || lower.contains("packages to")
        || lower.contains("(default="))
        && trimmed.ends_with(':')
    {
        return DetectedPrompt::TextInput {
            prompt: trimmed.to_string(),
        };
    }

    DetectedPrompt::None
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
    (100, 28)
}

fn truncate_cols(s: &str, max_cols: usize) -> String {
    if s.chars().count() <= max_cols {
        s.to_string()
    } else if max_cols <= 1 {
        s.chars().take(max_cols).collect()
    } else {
        let mut out: String = s.chars().take(max_cols - 1).collect();
        out.push('…');
        out
    }
}

fn wrap_line(line: &str, max_cols: usize) -> Vec<String> {
    let w = max_cols.max(8);
    if line.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut vis_count = 0usize;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            cur.push(ch);
            cur.push(chars.next().unwrap());
            while let Some(&nc) = chars.peek() {
                cur.push(chars.next().unwrap());
                if ('@'..='~').contains(&nc) {
                    break;
                }
            }
            continue;
        }
        if vis_count >= w {
            cur.push_str("\x1b[0m");
            out.push(std::mem::take(&mut cur));
            vis_count = 0;
        }
        cur.push(ch);
        vis_count += 1;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn strip_pkg_version(pkg_token: &str) -> &str {
    let mut parts = pkg_token.rsplitn(3, '-');
    let _rel = parts.next();
    let _ver = parts.next();
    parts.next().unwrap_or(pkg_token)
}

fn fetch_package_details(pkg_token: &str) -> Vec<String> {
    let pkg_name = strip_pkg_version(pkg_token);
    let out = std::process::Command::new("pacman")
        .args(["-Si", pkg_name])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .or_else(|| {
            std::process::Command::new("pacman")
                .args(["-Qi", pkg_name])
                .output()
                .ok()
                .filter(|o| o.status.success())
        });

    let Some(output) = out else {
        return vec![format!("    Info: {pkg_name} (metadata unavailable)")];
    };

    let text = String::from_utf8_lossy(&output.stdout);
    let wanted = ["Description", "Download Size", "Installed Size", "Depends On", "URL"];
    let mut details = Vec::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            if wanted.contains(&key) {
                details.push(format!("    {key:<14}: {}", v.trim()));
            }
        }
    }
    if details.is_empty() {
        details.push(format!("    Package: {pkg_name}"));
    }
    details
}

struct VisualLine {
    text: String,
    pkg_token: Option<String>,
    soft_wrapped: bool,
}

fn push_pkg_lines(state: &InstallState, cols: usize, pkg: &str, visual: &mut Vec<VisualLine>) {
    let is_exp = state.expanded_pkgs.contains(pkg);
    let arrow = if is_exp { "▾" } else { "▸" };
    let header_line = format!("  {arrow} \x1b[36m{pkg}\x1b[0m");
    for (i, w) in wrap_line(&header_line, cols).into_iter().enumerate() {
        visual.push(VisualLine {
            text: w,
            pkg_token: if i == 0 { Some(pkg.to_string()) } else { None },
            soft_wrapped: i > 0,
        });
    }
    if is_exp
        && let Some(details) = state.pkg_info_cache.get(pkg) {
            for d in details {
                for (i, w) in wrap_line(d, cols).into_iter().enumerate() {
                    visual.push(VisualLine {
                        text: w,
                        pkg_token: None,
                        soft_wrapped: i > 0,
                    });
                }
            }
        }
}

fn build_visual_lines(state: &InstallState, cols: usize) -> Vec<VisualLine> {
    let mut visual: Vec<VisualLine> = Vec::new();
    let mut in_pkg_list = false;

    let mut process_line = |raw: &str| {
        let plain = strip_ansi(raw);
        let trimmed = plain.trim();
        if (trimmed.starts_with("Packages (") || trimmed.starts_with("Aur ("))
            && let Some(close_paren) = trimmed.find(')') {
                let header = &trimmed[..=close_paren];
                let rest = trimmed[close_paren + 1..].trim();
                if !rest.is_empty() {
                    in_pkg_list = true;
                    visual.push(VisualLine {
                        text: format!("\x1b[1m{header}:\x1b[0m"),
                        pkg_token: None,
                        soft_wrapped: false,
                    });
                    for pkg in rest.split_whitespace() {
                        push_pkg_lines(state, cols, pkg, &mut visual);
                    }
                    return;
                }
            }

        if in_pkg_list && plain.starts_with("  ") && !trimmed.is_empty() {
            for pkg in trimmed.split_whitespace() {
                push_pkg_lines(state, cols, pkg, &mut visual);
            }
        } else {
            in_pkg_list = false;
            for (i, w) in wrap_line(raw, cols).into_iter().enumerate() {
                visual.push(VisualLine {
                    text: w,
                    pkg_token: None,
                    soft_wrapped: i > 0,
                });
            }
        }
    };

    for raw in &state.lines {
        process_line(raw);
    }
    if !state.current_line.is_empty() {
        process_line(&state.current_line);
    }
    visual
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn copy_to_clipboard(text: &str) {
    if text.is_empty() {
        return;
    }
    let encoded = base64_encode(text.as_bytes());
    let osc = format!("\x1b]52;c;{encoded}\x07");
    let mut err = io::stderr();
    let _ = err.write_all(osc.as_bytes());
    let _ = err.flush();

    let owned = text.to_string();
    std::thread::spawn(move || {
        for (cmd, args) in [
            ("wl-copy", &[][..]),
            ("xclip", &["-selection", "clipboard"][..]),
            ("xsel", &["--clipboard", "--input"][..]),
        ] {
            if let Ok(mut child) = std::process::Command::new(cmd)
                .args(args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(owned.as_bytes());
                }
                let _ = child.wait();
                break;
            }
        }
    });
}

fn normalize_selection(a: TextPos, b: TextPos) -> (TextPos, TextPos) {
    if (a.line, a.col) <= (b.line, b.col) {
        (a, b)
    } else {
        (b, a)
    }
}

fn extract_selected_text(visual: &[VisualLine], sel: (TextPos, TextPos)) -> String {
    let (start, end) = normalize_selection(sel.0, sel.1);
    let mut out = String::new();
    for line_idx in start.line..=end.line {
        let Some(vline) = visual.get(line_idx) else {
            continue;
        };
        if line_idx > start.line && !vline.soft_wrapped {
            out.push('\n');
        }
        let plain = strip_ansi(&vline.text);
        let chars: Vec<char> = plain.chars().collect();
        let c_start = if line_idx == start.line {
            start.col.min(chars.len())
        } else {
            0
        };
        let c_end = if line_idx == end.line {
            (end.col + 1).min(chars.len())
        } else {
            chars.len()
        };
        if c_start < c_end {
            let slice: String = chars[c_start..c_end].iter().collect();
            let next_is_soft = visual.get(line_idx + 1).is_some_and(|nv| nv.soft_wrapped);
            if line_idx < end.line && next_is_soft {
                out.push_str(&slice);
            } else {
                out.push_str(slice.trim_end());
            }
        }
    }
    out
}

fn parse_sgr_mouse_event(bytes: &[u8]) -> Option<(u16, u16, u16, bool)> {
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

fn render_log_line_with_selection(
    line: &str,
    line_idx: usize,
    content_w: usize,
    sel: Option<(TextPos, TextPos)>,
    is_focused: bool,
) -> String {
    let vis_len = visible_len(line).min(content_w);
    let trail_spaces = content_w.saturating_sub(vis_len);

    if let Some((a, b)) = sel {
        let (start, end) = normalize_selection(a, b);
        if line_idx >= start.line && line_idx <= end.line {
            let plain = strip_ansi(line);
            let chars: Vec<char> = plain.chars().collect();
            let c_start = if line_idx == start.line {
                start.col.min(content_w)
            } else {
                0
            };
            let c_end = if line_idx == end.line {
                (end.col + 1).min(content_w)
            } else {
                content_w
            };

            let mut out = String::with_capacity(content_w + 32);
            let mut in_sel = false;
            for col in 0..content_w {
                let want_sel = col >= c_start && col < c_end;
                if want_sel != in_sel {
                    if want_sel {
                        out.push_str("\x1b[7m");
                    } else {
                        out.push_str("\x1b[0m");
                    }
                    in_sel = want_sel;
                }
                out.push(chars.get(col).copied().unwrap_or(' '));
            }
            if in_sel {
                out.push_str("\x1b[0m");
            }
            return out;
        }
    }

    if is_focused {
        let plain = strip_ansi(line);
        let chars: Vec<char> = plain.chars().collect();
        let vis: String = chars[..chars.len().min(content_w)].iter().collect();
        let trail = content_w.saturating_sub(vis.chars().count());
        return format!("\x1b[48;5;236;1;36m{vis}{}\x1b[0m", " ".repeat(trail));
    }

    let mut out = String::with_capacity(line.len() + trail_spaces + 8);
    let mut col = 0usize;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            out.push(c);
            out.push(chars.next().unwrap());
            while let Some(&nc) = chars.peek() {
                out.push(chars.next().unwrap());
                if ('@'..='~').contains(&nc) {
                    break;
                }
            }
            continue;
        }
        if col >= content_w {
            break;
        }
        out.push(c);
        col += 1;
    }
    out.push_str("\x1b[0m");
    if trail_spaces > 0 {
        out.push_str(&" ".repeat(trail_spaces));
    }
    out
}

fn render_too_small(cols: usize, rows: usize, min_cols: usize, min_rows: usize) -> String {
    if cols < 16 || rows < 5 {
        let msg: String = "Resize".chars().take(cols.max(1)).collect();
        return format!("\x1b[H{msg}");
    }
    let inner = cols - 2;
    let cur_s = format!("Current: {cols}x{rows}");
    let min_s = format!("Minimum: {min_cols}x{min_rows}");
    let msgs = [
        "Terminal too small",
        cur_s.as_str(),
        min_s.as_str(),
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
                truncate_cols(m, inner)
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

fn render_install_frame(state: &mut InstallState, cols: usize, rows: usize) -> String {
    const MIN_COLS: usize = 48;
    const MIN_ROWS: usize = 12;
    if cols < MIN_COLS || rows < MIN_ROWS {
        return render_too_small(cols, rows, MIN_COLS, MIN_ROWS);
    }
    let inner = cols.saturating_sub(2);
    let log_content_w = inner.saturating_sub(2);

    // Top box: 4 lines (header + stage/progress + separator), Bottom box: 3 lines -> 7 fixed lines
    let log_rows = rows.saturating_sub(7);
    state.last_log_rows = log_rows;
    let visual = build_visual_lines(state, log_content_w);
    let total = visual.len();
    state.last_total_visual = total;
    let max_scroll = total.saturating_sub(log_rows);
    if state.auto_scroll {
        state.scroll_offset = max_scroll;
    } else {
        state.scroll_offset = state.scroll_offset.min(max_scroll);
    }

    let mut out = String::with_capacity(cols * rows + 256);
    out.push_str("\x1b[H");

    let scroll_tag = if state.auto_scroll {
        String::new()
    } else {
        format!(" │ +{}/{}", state.scroll_offset, max_scroll)
    };
    let pkg_tag = if state.package_count > 0 {
        format!(" │ Packages: {}", state.package_count)
    } else {
        String::new()
    };
    let copy_tag = state
        .copied_notice
        .as_deref()
        .map(|s| format!(" │ {s}"))
        .unwrap_or_default();
    let header_text = format!(
        " soku — Install & Build{pkg_tag}{scroll_tag}{copy_tag}"
    );
    let hdr_w = header_text.chars().count();
    let hdr_padded = if hdr_w >= inner {
        truncate_cols(&header_text, inner)
    } else {
        format!("{header_text}{}", " ".repeat(inner - hdr_w))
    };

    let pkg_prefix = state
        .current_pkg
        .as_deref()
        .map(|p| format!("[{p}] "))
        .unwrap_or_default();
    let prog_suffix = if let Some((cur, tot)) = state.stage_progress {
        let ratio = cur as f64 / tot.max(1) as f64;
        let bar = crate::tui::render_bar(ratio, 14, state.fira_code);
        format!("  {bar} {cur}/{tot}")
    } else {
        String::new()
    };
    let stage_max = inner.saturating_sub(prog_suffix.chars().count() + 2);
    let stage_left = truncate_cols(&format!(" {pkg_prefix}{}", state.current_stage), stage_max);
    let gap = inner.saturating_sub(stage_left.chars().count() + prog_suffix.chars().count() + 1);
    let stage_line = format!("{stage_left}{}{prog_suffix} ", " ".repeat(gap));

    out.push_str(&format!("╭{}╮\n", "─".repeat(inner)));
    out.push_str(&format!("│\x1b[1;36m{hdr_padded}\x1b[0m│\n"));
    out.push_str(&format!("│\x1b[33m{}\x1b[0m│\n", truncate_cols(&stage_line, inner)));
    out.push_str(&format!("├{}┤\n", "─".repeat(inner)));

    for slot in 0..log_rows {
        let idx = state.scroll_offset + slot;
        let is_focused = state.focused_line == Some(idx);
        let rendered = if let Some(vline) = visual.get(idx) {
            render_log_line_with_selection(&vline.text, idx, log_content_w, state.selection, is_focused)
        } else {
            " ".repeat(log_content_w)
        };
        out.push_str(&format!("│ {rendered} │\n"));
    }

    out.push_str(&format!("├{}┤\n", "─".repeat(inner)));
    let (bottom_visible_len, bottom_styled) = match &state.prompt {
        DetectedPrompt::YesNo { question, .. } => {
            let yes_btn = if state.yes_selected {
                "\x1b[1;30;42m[ Yes ]\x1b[0m"
            } else {
                "  Yes  "
            };
            let no_btn = if !state.yes_selected {
                "\x1b[1;30;41m[ No ]\x1b[0m"
            } else {
                "  No  "
            };
            let hint = if state.focused_line.is_some() {
                if inner >= 68 {
                    "(Enter: Toggle pkg │ y/n │ Tab: Prompt)"
                } else {
                    "(Enter: Pkg │ Tab)"
                }
            } else if inner >= 54 {
                "(Left/Right/y/n, Enter)"
            } else {
                "(y/n, Enter)"
            };
            let overhead = 1 + 2 + 7 + 2 + 6 + 2 + hint.chars().count();
            let q = truncate_cols(question, inner.saturating_sub(overhead));
            let vis_len = 1 + q.chars().count() + 2 + 7 + 2 + 6 + 2 + hint.chars().count();
            (vis_len, format!(" {q}  {yes_btn}  {no_btn}  {hint}"))
        }
        DetectedPrompt::Password { label } => {
            let masked = "*".repeat(state.input_buf.chars().count());
            let s = truncate_cols(&format!(" {label} {masked}_"), inner);
            (s.chars().count(), s)
        }
        DetectedPrompt::TextInput { prompt } => {
            let s = truncate_cols(&format!(" {prompt} {}_", state.input_buf), inner);
            (s.chars().count(), s)
        }
        DetectedPrompt::None => {
            if state.finished {
                let msg = truncate_cols(
                    &format!(
                        " Exited with code {} │ Press Enter / q / Esc to close │ Mouse drag to copy",
                        state.exit_code
                    ),
                    inner,
                );
                let vis = msg.chars().count();
                (vis, format!("\x1b[31m{msg}\x1b[0m"))
            } else {
                let s = if state.input_buf.is_empty() {
                    truncate_cols(
                        " Running paru… │ Type + Enter to send input │ PgUp/PgDn to scroll",
                        inner,
                    )
                } else {
                    truncate_cols(&format!(" Input: {}_", state.input_buf), inner)
                };
                (s.chars().count(), s)
            }
        }
    };
    let pad_right = " ".repeat(inner.saturating_sub(bottom_visible_len));
    out.push_str(&format!("│{bottom_styled}{pad_right}│\n"));
    out.push_str(&format!("╰{}╯", "─".repeat(inner)));
    out
}

static RESIZED: AtomicBool = AtomicBool::new(false);
static PTY_ORIG_TERMIOS: Mutex<Option<libc::termios>> = Mutex::new(None);
static PTY_CHILD_PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

extern "C" fn handle_sigwinch(_sig: libc::c_int) {
    RESIZED.store(true, Ordering::Relaxed);
}

extern "C" fn restore_pty_tui_on_signal(sig: libc::c_int) {
    let pid = PTY_CHILD_PID.load(Ordering::Relaxed);
    if pid > 0 {
        unsafe {
            libc::kill(pid, libc::SIGINT);
        }
    }
    if let Ok(g) = PTY_ORIG_TERMIOS.try_lock()
        && let Some(orig) = *g {
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig);
            }
        }
    let seq = b"\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[2J\x1b[H\x1b[?25h\x1b[?1049l";
    unsafe {
        libc::write(
            libc::STDERR_FILENO,
            seq.as_ptr() as *const libc::c_void,
            seq.len(),
        );
        libc::_exit(128 + sig);
    }
}

struct PtyTuiGuard {
    orig_termios: libc::termios,
}

impl PtyTuiGuard {
    fn enter() -> Result<Self> {
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut orig) } != 0 {
            anyhow::bail!("tcgetattr failed");
        }
        if let Ok(mut g) = PTY_ORIG_TERMIOS.lock() {
            *g = Some(orig);
        }
        let mut raw = orig;
        raw.c_lflag &= !(libc::ECHO | libc::ICANON);
        raw.c_cc[libc::VMIN] = 0;
        raw.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } != 0 {
            anyhow::bail!("tcsetattr failed");
        }

        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handle_sigwinch as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());

            let mut sa_term: libc::sigaction = std::mem::zeroed();
            sa_term.sa_sigaction = restore_pty_tui_on_signal as *const () as usize;
            libc::sigemptyset(&mut sa_term.sa_mask);
            sa_term.sa_flags = 0;
            libc::sigaction(libc::SIGINT, &sa_term, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &sa_term, std::ptr::null_mut());
        }

        let mut err = io::stderr();
        let _ = err.write_all(b"\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[2J\x1b[H");
        let _ = err.flush();

        Ok(Self { orig_termios: orig })
    }
}

impl Drop for PtyTuiGuard {
    fn drop(&mut self) {
        PTY_CHILD_PID.store(0, Ordering::Relaxed);
        if let Ok(mut g) = PTY_ORIG_TERMIOS.lock() {
            *g = None;
        }
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.orig_termios);
        }
        let mut err = io::stderr();
        let _ = err.write_all(b"\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[2J\x1b[H\x1b[?25h\x1b[?1049l");
        let _ = err.flush();
    }
}

fn spawn_paru_in_pty(paru_bin: &str, args: &[String], cols: usize, rows: usize) -> Result<(RawFd, libc::pid_t)> {
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    let ws = libc::winsize {
        ws_row: rows.saturating_sub(7).max(6) as u16,
        ws_col: cols.saturating_sub(4).max(20) as u16,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };

    if unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &ws,
        )
    } != 0
    {
        anyhow::bail!("openpty failed");
    }

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
        anyhow::bail!("fork failed");
    }

    if pid == 0 {
        unsafe {
            libc::close(master);
            libc::setsid();
            libc::ioctl(slave, libc::TIOCSCTTY, 0);
            libc::dup2(slave, libc::STDIN_FILENO);
            libc::dup2(slave, libc::STDOUT_FILENO);
            libc::dup2(slave, libc::STDERR_FILENO);
            if slave > 2 {
                libc::close(slave);
            }
            std::env::set_var("PAGER", "cat");
            std::env::set_var("PARU_PAGER", "cat");
            std::env::set_var("SOKU_IN_STAGE2", "1");
            // Speed up cargo & git fetches during AUR builds (HTTP/2, parallel submodules, CLI git)
            if std::env::var_os("CARGO_TERM_COLOR").is_none() {
                std::env::set_var("CARGO_TERM_COLOR", "always");
            }
            if std::env::var_os("CARGO_NET_GIT_FETCH_WITH_CLI").is_none() {
                std::env::set_var("CARGO_NET_GIT_FETCH_WITH_CLI", "true");
            }
            if std::env::var_os("CARGO_NET_MULTIPLEXING").is_none() {
                std::env::set_var("CARGO_NET_MULTIPLEXING", "true");
            }
            if std::env::var_os("GIT_CONFIG_COUNT").is_none() {
                std::env::set_var("GIT_CONFIG_COUNT", "3");
                std::env::set_var("GIT_CONFIG_KEY_0", "http.version");
                std::env::set_var("GIT_CONFIG_VALUE_0", "HTTP/2");
                std::env::set_var("GIT_CONFIG_KEY_1", "fetch.parallel");
                std::env::set_var("GIT_CONFIG_VALUE_1", "0");
                std::env::set_var("GIT_CONFIG_KEY_2", "http.postBuffer");
                std::env::set_var("GIT_CONFIG_VALUE_2", "524288000");
            }
        }

        let c_bin = CString::new(paru_bin).unwrap();
        let mut c_args: Vec<CString> = Vec::with_capacity(args.len() + 1);
        c_args.push(c_bin.clone());
        for a in args {
            if let Ok(ca) = CString::new(a.as_str()) {
                c_args.push(ca);
            }
        }
        let mut ptrs: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe {
            libc::execvp(c_bin.as_ptr(), ptrs.as_ptr());
            libc::_exit(127);
        }
    }

    unsafe {
        libc::close(slave);
    }
    Ok((master, pid))
}

fn write_to_pty(fd: RawFd, data: &[u8]) {
    unsafe {
        libc::write(fd, data.as_ptr() as *const libc::c_void, data.len());
    }
}

pub fn run_install_tui(paru_bin: &str, args: &[String], fira_code: bool) -> Result<i32> {
    let (init_cols, init_rows) = get_terminal_size();
    let _guard = PtyTuiGuard::enter()?;
    let (master_fd, child_pid) = spawn_paru_in_pty(paru_bin, args, init_cols, init_rows)
        .context("failed to start paru in PTY")?;
    PTY_CHILD_PID.store(child_pid, Ordering::Relaxed);

    let state = Arc::new(Mutex::new(InstallState::new(fira_code)));
    let state_reader = Arc::clone(&state);

    let reader_handle = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe {
                libc::read(
                    master_fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
            let mut st = state_reader.lock().unwrap();
            st.push_bytes(&buf[..n as usize]);
        }
    });

    let mut in_buf = [0u8; 32];
    let mut last_size = (0usize, 0usize);
    let mut last_rendered_rev: u64 = 0;

    loop {
        let (cols, rows) = get_terminal_size();
        let mut need_redraw = false;
        if RESIZED.swap(false, Ordering::Relaxed) || (cols, rows) != last_size {
            if last_size != (0, 0) {
                let ws = libc::winsize {
                    ws_row: rows.saturating_sub(7).max(6) as u16,
                    ws_col: cols.saturating_sub(4).max(20) as u16,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                };
                unsafe {
                    libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws);
                }
                let mut err = io::stderr();
                let _ = err.write_all(b"\x1b[2J");
            }
            last_size = (cols, rows);
            need_redraw = true;
        }

        let already_finished = state.lock().unwrap().finished;
        if !already_finished {
            let mut status: libc::c_int = 0;
            let wait_res = unsafe { libc::waitpid(child_pid, &mut status, libc::WNOHANG) };
            if wait_res == child_pid {
                let code = if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else {
                    1
                };
                // Give the PTY reader thread a moment to flush final error lines before marking finished
                std::thread::sleep(Duration::from_millis(50));
                let mut st = state.lock().unwrap();
                st.finished = true;
                st.exit_code = code;
                st.revision = st.revision.wrapping_add(1);
                if code == 0 {
                    break;
                }
            }
        }

        {
            let mut st = state.lock().unwrap();
            if need_redraw || st.revision != last_rendered_rev {
                last_rendered_rev = st.revision;
                let frame = render_install_frame(&mut st, cols, rows);
                let mut err = io::stderr();
                let _ = err.write_all(frame.as_bytes());
                let _ = err.flush();
            }
        }

        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let pr = unsafe { libc::poll(&mut pfd, 1, 50) };
        if pr == 0 {
            let mut st = state.lock().unwrap();
            if st.dragging
                && let Some(edge) = st.drag_edge {
                    let log_rows = rows.saturating_sub(7);
                    if edge < 0 {
                        st.scroll_up(1);
                        let new_line = st.scroll_offset;
                        let col = st.drag_col;
                        if let Some((start, _)) = st.selection {
                            st.selection = Some((start, TextPos { line: new_line, col }));
                            st.revision = st.revision.wrapping_add(1);
                        }
                    } else if edge > 0 {
                        st.scroll_down(1);
                        let new_line = st.scroll_offset + log_rows.saturating_sub(1);
                        let col = st.drag_col;
                        if let Some((start, _)) = st.selection {
                            st.selection = Some((start, TextPos { line: new_line, col }));
                            st.revision = st.revision.wrapping_add(1);
                        }
                    }
                }
            continue;
        }
        if pr > 0 {
            let n = unsafe {
                libc::read(
                    libc::STDIN_FILENO,
                    in_buf.as_mut_ptr() as *mut libc::c_void,
                    in_buf.len(),
                )
            };
            if n > 0 {
                let b = &in_buf[..n as usize];
                let mut st = state.lock().unwrap();
                st.revision = st.revision.wrapping_add(1);

                if let Some((btn, x, y, pressed)) = parse_sgr_mouse_event(b) {
                    let log_rows = rows.saturating_sub(7);
                    let log_content_w = cols.saturating_sub(4);
                    let clamp_pos = |mx: u16, my: u16, scroll: usize| -> TextPos {
                        let clamped_y = (my as usize).clamp(5, 4 + log_rows.max(1)) - 5;
                        let clamped_x = (mx as usize).clamp(3, 2 + log_content_w.max(1)) - 3;
                        TextPos {
                            line: scroll + clamped_y,
                            col: clamped_x,
                        }
                    };

                    if pressed {
                        match btn {
                            0 => {
                                let pos = clamp_pos(x, y, st.scroll_offset);
                                st.selection = Some((pos, pos));
                                st.dragging = true;
                                st.drag_edge = None;
                                st.drag_col = pos.col;
                                st.copied_notice = None;
                            }
                            32 if st.dragging => {
                                let top_y = 5usize;
                                let bot_y = 4 + log_rows.max(1);
                                if (y as usize) < top_y {
                                    st.scroll_up(1);
                                    st.drag_edge = Some(-1);
                                } else if (y as usize) > bot_y {
                                    st.scroll_down(1);
                                    st.drag_edge = Some(1);
                                } else {
                                    st.drag_edge = None;
                                }
                                let pos = clamp_pos(x, y, st.scroll_offset);
                                st.drag_col = pos.col;
                                if let Some((start, _)) = st.selection {
                                    st.selection = Some((start, pos));
                                }
                            }
                            64 | 96 => {
                                st.scroll_up(1);
                                if st.dragging {
                                    let pos = clamp_pos(x, y, st.scroll_offset);
                                    if let Some((start, _)) = st.selection {
                                        st.selection = Some((start, pos));
                                    }
                                }
                            }
                            65 | 97 => {
                                st.scroll_down(1);
                                if st.dragging {
                                    let pos = clamp_pos(x, y, st.scroll_offset);
                                    if let Some((start, _)) = st.selection {
                                        st.selection = Some((start, pos));
                                    }
                                }
                            }
                            _ => {}
                        }
                    } else if btn == 0 && st.dragging {
                        let pos = clamp_pos(x, y, st.scroll_offset);
                        if let Some((start, _)) = st.selection {
                            if start == pos {
                                let visual = build_visual_lines(&st, log_content_w);
                                if let Some(pkg) = visual.get(pos.line).and_then(|v| v.pkg_token.clone()) {
                                    st.selection = None;
                                    st.toggle_package(&pkg);
                                }
                            } else {
                                st.selection = Some((start, pos));
                                let visual = build_visual_lines(&st, log_content_w);
                                let selected = extract_selected_text(&visual, (start, pos));
                                if !selected.is_empty() {
                                    copy_to_clipboard(&selected);
                                    st.copied_notice = Some(format!("Copied {} chars!", selected.chars().count()));
                                }
                            }
                        }
                        st.dragging = false;
                        st.drag_edge = None;
                    }
                    continue;
                }

                if st.finished && matches!(b, [13] | [10] | [b'q'] | [b'Q'] | [27] | [3]) {
                    break;
                }

                match b {
                    [27, b'[', b'A'] => st.move_focus(-1, cols.saturating_sub(4)),
                    [27, b'[', b'B'] => st.move_focus(1, cols.saturating_sub(4)),
                    [27, b'[', b'5', b'~'] => {
                        let step = st.last_log_rows.max(5);
                        st.scroll_up(step);
                    }
                    [27, b'[', b'6', b'~'] => {
                        let step = st.last_log_rows.max(5);
                        st.scroll_down(step);
                    }
                    [27, b'[', b'F'] | [27, b'[', b'4', b'~'] => st.snap_to_bottom(),
                    [27, b'[', b'D'] | [27, b'[', b'C'] => {
                        if matches!(st.prompt, DetectedPrompt::YesNo { .. }) {
                            st.yes_selected = !st.yes_selected;
                        } else if let Some(fl) = st.focused_line {
                            let log_content_w = cols.saturating_sub(4);
                            let visual = build_visual_lines(&st, log_content_w);
                            if let Some(pkg) = visual.get(fl).and_then(|v| v.pkg_token.clone()) {
                                let want_expand = b == [27, b'[', b'C'];
                                let is_exp = st.expanded_pkgs.contains(&pkg);
                                if want_expand != is_exp {
                                    st.toggle_package(&pkg);
                                }
                            }
                        }
                    }
                    [b' '] if st.input_buf.is_empty() => {
                        if let Some(fl) = st.focused_line {
                            let log_content_w = cols.saturating_sub(4);
                            let visual = build_visual_lines(&st, log_content_w);
                            if let Some(pkg) = visual.get(fl).and_then(|v| v.pkg_token.clone()) {
                                st.toggle_package(&pkg);
                                continue;
                            }
                        }
                        st.input_buf.push(' ');
                    }
                    [27] | [b'\t'] => {
                        st.focused_line = None;
                    }
                    [b'\r'] | [b'\n'] => {
                        if let Some(fl) = st.focused_line {
                            let log_content_w = cols.saturating_sub(4);
                            let visual = build_visual_lines(&st, log_content_w);
                            if let Some(pkg) = visual.get(fl).and_then(|v| v.pkg_token.clone()) {
                                st.toggle_package(&pkg);
                                continue;
                            }
                        }
                        match &st.prompt {
                            DetectedPrompt::YesNo { question, .. } => {
                                let confirmed = st.yes_selected;
                                let is_install_confirm = question.to_ascii_lowercase().contains("proceed with installation");
                                let ans = if confirmed { b"y\n" } else { b"n\n" };
                                write_to_pty(master_fd, ans);
                                st.prompt = DetectedPrompt::None;
                                if confirmed && is_install_confirm {
                                    st.clear_for_next_phase();
                                }
                            }
                            _ => {
                                let mut payload = st.input_buf.as_bytes().to_vec();
                                payload.push(b'\n');
                                write_to_pty(master_fd, &payload);
                                st.input_buf.clear();
                                st.prompt = DetectedPrompt::None;
                            }
                        }
                    }
                    [127] | [8] => {
                        st.input_buf.pop();
                    }
                    [c] if !c.is_ascii_control() => {
                        if let DetectedPrompt::YesNo { question, .. } = &st.prompt {
                            let is_install_confirm = question.to_ascii_lowercase().contains("proceed with installation");
                            if *c == b'y' || *c == b'Y' {
                                write_to_pty(master_fd, b"y\n");
                                st.prompt = DetectedPrompt::None;
                                if is_install_confirm {
                                    st.clear_for_next_phase();
                                }
                                continue;
                            } else if *c == b'n' || *c == b'N' {
                                write_to_pty(master_fd, b"n\n");
                                st.prompt = DetectedPrompt::None;
                                continue;
                            }
                        }
                        st.input_buf.push(*c as char);
                    }
                    _ => {}
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    unsafe {
        libc::close(master_fd);
    }
    let _ = reader_handle.join();
    let code = state.lock().unwrap().exit_code;
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prompt_detection() {
        assert_eq!(
            detect_prompt(":: Proceed with installation? [Y/n]"),
            DetectedPrompt::YesNo {
                question: ":: Proceed with installation? [Y/n]".into(),
                default_yes: true
            }
        );
        assert_eq!(
            detect_prompt(":: Remove make dependencies? [y/N]"),
            DetectedPrompt::YesNo {
                question: ":: Remove make dependencies? [y/N]".into(),
                default_yes: false
            }
        );
        assert_eq!(
            detect_prompt("[sudo] password for user:"),
            DetectedPrompt::Password {
                label: "[sudo] password for user:".into()
            }
        );
        assert_eq!(
            detect_prompt("Enter a number (default=1):"),
            DetectedPrompt::TextInput {
                prompt: "Enter a number (default=1):".into()
            }
        );
    }

    #[test]
    fn test_borderless_log_rendering_for_copying() {
        let mut st = InstallState::new(false);
        st.push_bytes(b"Packages (4) linux-6.12  mesa-24.3\n               git-2.47  ripgrep-14.1\n\nCompiling soku v0.2.0\r\n   Finished release target\n:: Proceed with installation? [Y/n]");
        let frame = render_install_frame(&mut st, 90, 18);
        assert!(frame.contains("Packages (4):"));
        assert!(frame.contains("  ▸ \x1b[36mlinux-6.12\x1b[0m"));
        assert!(frame.contains("  ▸ \x1b[36mmesa-24.3\x1b[0m"));
        assert!(frame.contains("  ▸ \x1b[36mgit-2.47\x1b[0m"));
        assert!(frame.contains("  ▸ \x1b[36mripgrep-14.1\x1b[0m"));
        assert!(frame.contains("[ Yes ]"));
    }

    #[test]
    fn test_collapsible_package_tree() {
        let mut st = InstallState::new(false);
        st.pkg_info_cache.insert(
            "linux-6.12.6-1".into(),
            vec!["    Description   : The Linux kernel".into()],
        );
        st.push_bytes(b"Packages (1) linux-6.12.6-1\n");
        let collapsed = render_install_frame(&mut st, 80, 14);
        assert!(collapsed.contains("  ▸ \x1b[36mlinux-6.12.6-1\x1b[0m"));
        assert!(!collapsed.contains("The Linux kernel"));

        st.toggle_package("linux-6.12.6-1");
        let expanded = render_install_frame(&mut st, 80, 14);
        assert!(expanded.contains("  ▾ \x1b[36mlinux-6.12.6-1\x1b[0m"));
        assert!(expanded.contains("The Linux kernel"));
    }

    #[test]
    fn test_custom_selection_and_extract() {
        let visual = vec![
            VisualLine { text: "Packages (2):".to_string(), pkg_token: None, soft_wrapped: false },
            VisualLine { text: "  ▸ \x1b[36mlinux-6.12\x1b[0m".to_string(), pkg_token: Some("linux-6.12".into()), soft_wrapped: false },
            VisualLine { text: "  ▸ \x1b[36mmesa-24.3\x1b[0m".to_string(), pkg_token: Some("mesa-24.3".into()), soft_wrapped: false },
        ];
        let sel = (TextPos { line: 1, col: 4 }, TextPos { line: 2, col: 12 });
        let extracted = extract_selected_text(&visual, sel);
        assert_eq!(extracted, "linux-6.12\n  ▸ mesa-24.3");

        let mut st = InstallState::new(false);
        st.push_bytes(b"hello world");
        st.selection = Some((TextPos { line: 0, col: 0 }, TextPos { line: 0, col: 4 }));
        let frame = render_install_frame(&mut st, 60, 12);
        assert!(frame.contains("\x1b[7mhello\x1b[0m"));
    }

    #[test]
    fn test_extract_soft_wrapped_line_has_no_newline() {
        let mut st = InstallState::new(false);
        st.push_bytes(b"   Compiling craft-pdf v0.1.0 (https://github.com/storytold/craft-libs#90305da6)\n");
        let visual = build_visual_lines(&st, 40);
        assert!(visual.len() >= 2);
        assert!(visual[1].soft_wrapped);
        let extracted = extract_selected_text(
            &visual,
            (TextPos { line: 0, col: 0 }, TextPos { line: 1, col: 39 }),
        );
        assert_eq!(
            extracted,
            "   Compiling craft-pdf v0.1.0 (https://github.com/storytold/craft-libs#90305da6)"
        );
    }

    #[test]
    fn test_base64_and_drag_mouse_parse() {
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(
            parse_sgr_mouse_event(b"\x1b[<32;15;8M"),
            Some((32, 15, 8, true))
        );
        assert_eq!(
            parse_sgr_mouse_event(b"\x1b[<0;15;8m"),
            Some((0, 15, 8, false))
        );
    }

    #[test]
    fn test_scroll_uses_visual_lines_not_raw_lines() {
        let mut st = InstallState::new(false);
        st.push_bytes(b"Packages (6) a-1-1 b-1-1 c-1-1 d-1-1 e-1-1 f-1-1\n");
        let _ = render_install_frame(&mut st, 80, 12);
        assert_eq!(st.last_total_visual, 7);
        assert_eq!(st.max_scroll(), 2);

        st.scroll_up(2);
        assert_eq!(st.scroll_offset, 0);
        assert!(!st.auto_scroll);

        st.scroll_down(1);
        assert_eq!(st.scroll_offset, 1);
        assert!(!st.auto_scroll);
    }

    #[test]
    fn test_focus_only_selects_packages() {
        let mut st = InstallState::new(false);
        st.pkg_info_cache.insert(
            "linux-6.12-1".into(),
            vec!["    Description   : Kernel".into()],
        );
        st.push_bytes(b":: Starting...\nPackages (2) linux-6.12-1  mesa-24.3-1\n\nCompiling...\n");
        let _ = render_install_frame(&mut st, 80, 16);

        st.move_focus(1, 76);
        assert_eq!(st.focused_line, Some(2));
        st.toggle_package("linux-6.12-1");
        st.move_focus(1, 76);
        assert_eq!(st.focused_line, Some(4));
        st.move_focus(1, 76);
        assert_eq!(st.focused_line, Some(4));

        let frame = render_install_frame(&mut st, 80, 16);
        assert!(frame.contains("Enter: Toggle pkg") || !frame.contains("Yes"));
    }

    #[test]
    fn test_no_blank_line_spam_and_cursor_up() {
        let mut st = InstallState::new(false);
        st.push_bytes(b"line1\n\n\n\nline2\n");
        assert_eq!(st.lines, vec!["line1", "", "line2"]);

        st.push_bytes(b"progress 10%\nprogress 20%\n\x1b[2Aprogress 100%\ndone\n");
        assert_eq!(st.lines, vec!["line1", "", "line2", "progress 100%", "done"]);
    }

    #[test]
    fn test_tab_expansion_and_aur_list() {
        let mut st = InstallState::new(false);
        st.push_bytes(b"foreign\tnoctalia-git\nAur (2) yay-bin-13.1.1-1\n        prism-1.4.3-1\n");
        let frame = render_install_frame(&mut st, 80, 14);
        assert!(!frame.contains('\t'));
        assert!(frame.contains("foreign noctalia-git"));
        assert!(frame.contains("Aur (2):"));
        assert!(frame.contains("  ▸ \x1b[36myay-bin-13.1.1-1\x1b[0m"));
        assert!(frame.contains("  ▸ \x1b[36mprism-1.4.3-1\x1b[0m"));
    }

    #[test]
    fn test_ninja_cmake_progress_bar_parsed() {
        let mut st = InstallState::new(true);
        st.push_bytes(b"[37/358] Generating shader\r[93/358] Building CXX object foo.cpp.o");
        let frame = render_install_frame(&mut st, 90, 16);
        assert_eq!(st.stage_progress, Some((93, 358)));
        assert!(frame.contains("93/358"));
        assert!(frame.contains("Building CXX object"));
        assert!(frame.contains('\u{EE03}'));
    }

    #[test]
    fn test_ansi_colors_preserved_and_aligned() {
        let mut st = InstallState::new(false);
        st.push_bytes(b"\x1b[1;32m==>\x1b[0m \x1b[1mMaking package: foo 1.0-1\x1b[0m\n");
        let frame = render_install_frame(&mut st, 80, 14);
        assert!(frame.contains("\x1b[1;32m==>\x1b[0m"));
        assert_eq!(st.current_pkg.as_deref(), Some("foo 1.0-1"));
        for line in frame.lines() {
            assert_eq!(visible_len(line), 80, "line width mismatch: {line}");
        }
    }

    #[test]
    fn test_cargo_fetch_trailing_cr_stays_visible() {
        let mut st = InstallState::new(false);
        st.push_bytes(b"    Updating git repository `https://github.com/storytold/egui.git`\n");
        st.push_bytes(b"       Fetch [====>                    ]  20.87%, 4.57MiB/s     \r");
        let frame1 = render_install_frame(&mut st, 90, 14);
        assert!(frame1.contains("Fetch [====>"));
        assert!(frame1.contains("20.87%"));
        assert_eq!(st.stage_progress, Some((21, 100)));

        // Next CR-terminated update replaces the previous Fetch line cleanly
        st.push_bytes(b"       Fetch [========>                ]  45.10%, 6.10MiB/s     \r");
        let frame2 = render_install_frame(&mut st, 90, 14);
        assert!(!frame2.contains("20.87%"));
        assert!(frame2.contains("45.10%"));
        assert_eq!(st.stage_progress, Some((45, 100)));
    }

    #[test]
    fn test_cargo_building_progress_parsed() {
        let mut st = InstallState::new(true);
        st.push_bytes(b"    Building [=============>           ] 421/731: craft-theme, craft-xml\r");
        let frame = render_install_frame(&mut st, 90, 14);
        assert_eq!(st.stage_progress, Some((421, 731)));
        assert!(frame.contains("421/731"));
        assert!(frame.contains('\u{EE03}'));
    }

    #[test]
    fn test_cargo_crates_download_progress_parsed() {
        let mut st = InstallState::new(true);
        st.push_bytes(b" Downloading 23 crates, remaining bytes: 7.3MiB\r");
        assert_eq!(st.dl_total_crates, Some(23));
        assert_eq!(st.stage_progress, Some((0, 23)));

        st.push_bytes(b"  Downloaded arrayvec v0.7.8\n  Downloaded base64 v0.23.1\n");
        assert_eq!(st.stage_progress, Some((2, 23)));
        st.push_bytes(b" Downloading 5 crates, remaining bytes: 1.2MiB\r");
        assert_eq!(st.stage_progress, Some((18, 23)));
        let frame = render_install_frame(&mut st, 90, 14);
        assert!(frame.contains("18/23"));
    }

    #[test]
    fn test_install_tui_all_sizes_and_too_small() {
        let mut st = InstallState::new(true);
        st.push_bytes(b"==> Making package: testpkg 1.0-1\n[12/50] Building target\nPackages (2) testpkg-1.0-1  other-2.0-1\n:: Proceed with installation? [Y/n]");
        st.focused_line = Some(1);

        for (cols, rows) in [(30, 10), (47, 15), (60, 10)] {
            let frame = render_install_frame(&mut st, cols, rows);
            assert!(frame.contains("Terminal too small"), "expected warning at {cols}x{rows}");
            let lines: Vec<&str> = frame.lines().collect();
            assert_eq!(lines.len(), rows);
            for line in lines {
                assert_eq!(visible_len(line), cols, "too_small width mismatch at {cols}x{rows}: {line}");
            }
        }

        for (cols, rows) in [(48, 12), (55, 16), (80, 24), (130, 36)] {
            let frame = render_install_frame(&mut st, cols, rows);
            let lines: Vec<&str> = frame.lines().collect();
            assert_eq!(lines.len(), rows, "height mismatch at {cols}x{rows}");
            for line in lines {
                assert_eq!(visible_len(line), cols, "width mismatch at {cols}x{rows}: {line}");
            }
        }
    }
}
