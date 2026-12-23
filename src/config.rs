use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::downloader::DownloaderConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub jobs: usize,
    pub chunks: usize,
    pub min_chunk_size_kib: u64,
    pub timeout_secs: u64,
    pub retries: usize,
    pub show_progress: bool,
    pub fira_code: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            jobs: 5,
            chunks: 16,
            min_chunk_size_kib: 512,
            timeout_secs: 30,
            retries: 3,
            show_progress: true,
            fira_code: false,
        }
    }
}

impl AppConfig {
    pub fn to_downloader_config(&self) -> DownloaderConfig {
        let jobs = env_usize("SOKU_JOBS").unwrap_or(self.jobs).max(1);
        let chunks = env_usize("SOKU_CHUNKS").unwrap_or(self.chunks).max(1);
        DownloaderConfig {
            jobs,
            chunks,
            min_chunk_size: self.min_chunk_size_kib.max(64) * 1024,
            timeout_secs: self.timeout_secs.max(5),
            retries: self.retries,
            show_progress: self.show_progress,
            fira_code: self.fira_code,
        }
    }

    pub fn serialize(&self) -> String {
        format!(
            r#"#            _          
#  ___  ___ | | ___   _ 
# / __|/ _ \| |/ / | | |
# \__ \ (_) |   <| |_| |
# |___/\___/|_|\_\\__,_|
#
#  Accelerated paru & pacman wrapper
#  Edit this file anytime or run `soku setup` to reconfigure.

# ── Downloads ───────────────────────────────────────────────────

# Number of packages downloaded concurrently (default: 5)
jobs = {}

# Maximum HTTP Range chunks per file (default: 16)
chunks = {}

# Minimum chunk size in KiB; smaller files use 1 stream (default: 512)
min_chunk_size_kib = {}

# ── Network ─────────────────────────────────────────────────────

# Connection timeout in seconds (default: 30)
timeout_secs = {}

# Retry attempts per failed chunk or stream (default: 3)
retries = {}

# ── Interface ───────────────────────────────────────────────────

# Enable full-screen adaptive TUI (default: true)
show_progress = {}

# Use Fira Code progress bar & spinner glyphs U+EE00-U+EE0B (default: false)
fira_code = {}
"#,
            self.jobs,
            self.chunks,
            self.min_chunk_size_kib,
            self.timeout_secs,
            self.retries,
            self.show_progress,
            self.fira_code
        )
    }

    pub fn parse(content: &str) -> Self {
        let mut cfg = Self::default();
        for raw_line in content.lines() {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim().trim_matches('"').trim_matches('\'');
            match key {
                "jobs" => {
                    if let Ok(n) = val.parse::<usize>()
                        && n > 0 {
                            cfg.jobs = n;
                        }
                }
                "chunks" => {
                    if let Ok(n) = val.parse::<usize>()
                        && n > 0 {
                            cfg.chunks = n;
                        }
                }
                "min_chunk_size_kib" => {
                    if let Ok(n) = val.parse::<u64>()
                        && n >= 64 {
                            cfg.min_chunk_size_kib = n;
                        }
                }
                "timeout_secs" => {
                    if let Ok(n) = val.parse::<u64>()
                        && n >= 5 {
                            cfg.timeout_secs = n;
                        }
                }
                "retries" => {
                    if let Ok(n) = val.parse::<usize>() {
                        cfg.retries = n;
                    }
                }
                "show_progress" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.show_progress = b;
                    }
                }
                "fira_code" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.fira_code = b;
                    }
                }
                _ => {}
            }
        }
        cfg
    }
}

fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v > 0)
}

pub fn config_path() -> Result<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join("soku").join("config.toml"));
        }
    }
    let home = std::env::var("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("soku")
        .join("config.toml"))
}

pub fn load_from_path(path: &Path) -> Result<Option<AppConfig>> {
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    Ok(Some(AppConfig::parse(&text)))
}

pub fn save_to_path(path: &Path, cfg: &AppConfig) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    std::fs::write(path, cfg.serialize())
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

pub fn is_interactive() -> bool {
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 && libc::isatty(libc::STDERR_FILENO) == 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_roundtrip() {
        let cfg = AppConfig {
            jobs: 8,
            chunks: 24,
            min_chunk_size_kib: 256,
            timeout_secs: 45,
            retries: 5,
            show_progress: false,
            fira_code: true,
        };
        let text = cfg.serialize();
        let parsed = AppConfig::parse(&text);
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn test_config_save_and_load() {
        let tmp = std::env::temp_dir().join(format!("soku-cfg-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let cfg = AppConfig {
            jobs: 10,
            chunks: 12,
            ..Default::default()
        };
        save_to_path(&tmp, &cfg).unwrap();
        let loaded = load_from_path(&tmp).unwrap().unwrap();
        assert_eq!(loaded, cfg);
        let _ = std::fs::remove_file(&tmp);
    }
}
