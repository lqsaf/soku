use std::collections::HashSet;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use anyhow::Result;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::downloader::{DownloadTask, DownloaderConfig, download_many_with_tui};
use crate::install_tui::run_install_tui;
use crate::tui::TuiRenderer;

const PACMAN_CACHE_DIR: &str = "/var/cache/pacman/pkg";
const PACMAN_LOCK_FILE: &str = "/var/lib/pacman/db.lck";
const PARU_BIN: &str = "/usr/bin/paru";

async fn clear_stale_pacman_lock() {
    let lock = Path::new(PACMAN_LOCK_FILE);
    if !lock.exists() {
        return;
    }
    // Give any legitimately finishing pacman process up to 2s to release the lock
    for _ in 0..20 {
        if !lock.exists() {
            return;
        }
        let running = Command::new("pgrep")
            .args(["-x", "pacman"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);
        if !running {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let still_running = Command::new("pgrep")
        .args(["-x", "pacman"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false);

    if lock.exists() && !still_running {
        let _ = Command::new("sudo")
            .args(["-n", "rm", "-f", PACMAN_LOCK_FILE])
            .status()
            .await;
    }
}

fn has_short_flag(args: &[String], ch: char) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains(ch) {
            return true;
        }
    }
    false
}

pub fn extract_sync_targets(args: &[String]) -> Vec<String> {
    let value_flags: HashSet<&str> = [
        "--config",
        "--cachedir",
        "--dbpath",
        "--root",
        "--arch",
        "--assume-installed",
        "--ignore",
        "--ignoregroup",
        "--overwrite",
        "--color",
        "--hookdir",
        "--logfile",
        "--gpgdir",
        "--sysroot",
        "--repo",
        "--builddir",
        "--makepkg",
        "--pacman",
        "--sudo",
        "--git",
        "--asp",
        "--fm",
        "--completioninterval",
        "--sortby",
        "--searchby",
        "--mflags",
        "--gitflags",
        "--gpgflags",
        "--sudoflags",
        "--pacmanconf",
        "--makepkgconf",
        "--limit",
        "--maxconcurrentdownloads",
    ]
    .into_iter()
    .collect();

    let mut targets = Vec::new();
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if value_flags.contains(arg.as_str()) {
            skip_next = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        targets.push(arg.clone());
    }
    targets
}

pub fn should_prefetch(args: &[String]) -> bool {
    if args.is_empty() {
        return true;
    }

    for arg in args {
        if matches!(
            arg.as_str(),
            "-h" | "--help"
                | "-V"
                | "--version"
                | "-Q"
                | "-R"
                | "-U"
                | "-F"
                | "-T"
                | "-D"
                | "--print"
                | "--info"
                | "--search"
                | "--groups"
                | "--list"
                | "--clean"
        ) {
            return false;
        }
        if arg.starts_with('-') && !arg.starts_with("--")
            && arg[1..]
                .chars()
                .any(|c| matches!(c, 'p' | 'i' | 's' | 'g' | 'l' | 'c' | 'Q' | 'R' | 'U' | 'F' | 'T' | 'D' | 'h' | 'V'))
            {
                return false;
            }
    }

    has_short_flag(args, 'S') || args.iter().any(|a| a == "--sync")
}

/// Returns true when the command is an interactive package transaction
/// (install, upgrade, remove, cache clean, db modify) that should run in the Stage 2 TUI.
/// Read-only queries (`-Q`, `-Ss`, `-Si`, `-h`, `-V`) stay on stdout so their output remains visible.
pub fn should_use_tui(args: &[String]) -> bool {
    if should_prefetch(args) {
        return true;
    }
    for arg in args {
        if matches!(arg.as_str(), "-h" | "--help" | "-V" | "--version" | "--print") {
            return false;
        }
        if arg.starts_with('-')
            && !arg.starts_with("--")
            && arg[1..].chars().any(|c| matches!(c, 'h' | 'V' | 'p'))
        {
            return false;
        }
    }
    has_short_flag(args, 'R')
        || args.iter().any(|a| a == "--remove")
        || has_short_flag(args, 'U')
        || args.iter().any(|a| a == "--upgrade")
        || has_short_flag(args, 'D')
        || args.iter().any(|a| a == "--database")
        || ((has_short_flag(args, 'S') || args.iter().any(|a| a == "--sync"))
            && (has_short_flag(args, 'c') || args.iter().any(|a| a == "--clean")))
}

async fn is_sudo_cached() -> bool {
    Command::new("sudo")
        .args(["-n", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

async fn ensure_sudo_cached() -> bool {
    if is_sudo_cached().await {
        return true;
    }

    // Native sudo prompt preserves full PAM support (password, fingerprint, etc.)
    Command::new("sudo")
        .arg("-v")
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

fn strip_refresh_flags(args: &[String]) -> Vec<String> {
    if args.is_empty() {
        return vec!["-Su".to_string()];
    }
    args.iter()
        .filter_map(|a| {
            if a == "--refresh" {
                None
            } else if a.starts_with('-') && !a.starts_with("--") && a.contains('y') {
                let stripped: String = a.chars().filter(|&c| c != 'y').collect();
                if stripped == "-" { None } else { Some(stripped) }
            } else {
                Some(a.clone())
            }
        })
        .collect()
}

async fn resolve_repo_urls(
    args: &[String],
    tui: &TuiRenderer,
    already_synced: bool,
) -> (Vec<String>, Vec<String>) {
    let mut adjusted = if already_synced {
        strip_refresh_flags(args)
    } else {
        args.to_vec()
    };
    let has_y = !already_synced
        && (args.is_empty() || has_short_flag(args, 'y') || args.iter().any(|a| a == "--refresh"));
    let has_u = args.is_empty() || has_short_flag(args, 'u') || args.iter().any(|a| a == "--sysupgrade");

    if has_y {
        tui.set_status(Some("↻ Synchronizing package databases (pacman -Sy)…".to_string()));
        let mut cmd = Command::new("sudo");
        cmd.args(["-n", "pacman", "-Sy"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if args.iter().any(|a| a == "--noconfirm") {
            cmd.arg("--noconfirm");
        }

        let sync_ok = if let Ok(mut child) = cmd.spawn() {
            if let Some(stdout) = child.stdout.take() {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        tui.set_status(Some(format!("↻ {trimmed}")));
                    }
                }
            }
            child.wait().await.map(|s| s.success()).unwrap_or(false)
        } else {
            false
        };

        if sync_ok {
            adjusted = strip_refresh_flags(args);
        }
    }

    tui.set_status(Some("Resolving updates and package URLs…".to_string()));

    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    let has_needed = args.iter().any(|a| a == "--needed");

    if has_u {
        let mut sup_cmd = Command::new("pacman");
        sup_cmd.arg("-Sup");
        if has_needed {
            sup_cmd.arg("--needed");
        }
        if let Ok(out) = sup_cmd.output().await
            && out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                for line in text.lines() {
                    let u = line.trim();
                    if (u.starts_with("http://") || u.starts_with("https://")) && seen.insert(u.to_string()) {
                        urls.push(u.to_string());
                    }
                }
            }
    }

    let targets = extract_sync_targets(args);
    if !targets.is_empty() {
        let mut repo_targets = Vec::new();
        for t in targets {
            let ok = Command::new("pacman")
                .args(["-Si", &t])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                repo_targets.push(t);
            }
        }

        if !repo_targets.is_empty() {
            let mut sp_cmd = Command::new("pacman");
            sp_cmd.arg("-Sp");
            if has_needed {
                sp_cmd.arg("--needed");
            }
            sp_cmd.args(&repo_targets);
            if let Ok(out) = sp_cmd.output().await
                && out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout);
                    for line in text.lines() {
                        let u = line.trim();
                        if (u.starts_with("http://") || u.starts_with("https://")) && seen.insert(u.to_string()) {
                            urls.push(u.to_string());
                        }
                    }
                }
        }
    }

    (urls, adjusted)
}

pub async fn run_paru(args: Vec<String>, cfg: DownloaderConfig) -> Result<i32> {
    let mut final_args = args.clone();
    let is_prefetch = should_prefetch(&args);
    let interactive_tui = cfg.show_progress
        && unsafe { libc::isatty(libc::STDERR_FILENO) == 1 && libc::isatty(libc::STDIN_FILENO) == 1 };

    let mut downloaded: Vec<PathBuf> = Vec::new();
    let mut staging_dir: Option<PathBuf> = None;

    if is_prefetch {
        let has_y = args.is_empty() || has_short_flag(&args, 'y') || args.iter().any(|a| a == "--refresh");
        let mut already_synced = false;
        if has_y {
            if is_sudo_cached().await {
                clear_stale_pacman_lock().await;
            } else if interactive_tui {
                // Run sudo pacman -Sy inside PTY TUI so password/fingerprint prompt stays in TUI
                let mut sync_args = vec!["pacman".to_string(), "-Sy".to_string()];
                if args.iter().any(|a| a == "--noconfirm") {
                    sync_args.push("--noconfirm".to_string());
                }
                if run_install_tui("sudo", &sync_args, cfg.fira_code).unwrap_or(1) == 0 {
                    already_synced = true;
                }
            } else {
                let _ = ensure_sudo_cached().await;
                clear_stale_pacman_lock().await;
            }
        }

        let tui = Arc::new(TuiRenderer::start(
            1,
            cfg.jobs,
            cfg.chunks,
            cfg.show_progress,
            cfg.fira_code,
        ));
        let (urls, adjusted) = resolve_repo_urls(&args, &tui, already_synced).await;
        final_args = adjusted;

        if !urls.is_empty() {
            let cache_dir = Path::new(PACMAN_CACHE_DIR);
            let staging = std::env::temp_dir().join(format!("soku-{}", std::process::id()));
            let _ = tokio::fs::create_dir_all(&staging).await;

            let mut tasks = Vec::new();
            for url in urls {
                if let Some(fname) = url.rsplit('/').next() {
                    let cached = cache_dir.join(fname);
                    let cached_ok = tokio::fs::metadata(&cached).await.map(|m| m.len() > 0).unwrap_or(false);
                    if !cached_ok {
                        tasks.push(DownloadTask {
                            url: url.clone(),
                            dest: staging.join(fname),
                            optional: false,
                        });
                        let sig_name = format!("{fname}.sig");
                        let sig_cached = cache_dir.join(&sig_name);
                        let sig_ok = tokio::fs::metadata(&sig_cached).await.map(|m| m.len() > 0).unwrap_or(false);
                        if !sig_ok {
                            tasks.push(DownloadTask {
                                url: format!("{url}.sig"),
                                dest: staging.join(sig_name),
                                optional: true,
                            });
                        }
                    }
                }
            }

            if !tasks.is_empty() {
                tui.set_status(None);
                if let Ok(results) = download_many_with_tui(tasks, cfg.clone(), Arc::clone(&tui)).await {
                    downloaded = results
                        .into_iter()
                        .filter(|r| r.ok && !r.skipped && r.task.dest.exists())
                        .map(|r| r.task.dest)
                        .collect();
                }
            }

            // Drop TUI before Stage 2 / exec paru so alternate screen closes cleanly
            drop(tui);

            if !downloaded.is_empty() && !interactive_tui {
                let _ = ensure_sudo_cached().await;
                let _ = Command::new("sudo")
                    .args(["install", "-m", "644", "-t", PACMAN_CACHE_DIR])
                    .args(&downloaded)
                    .status()
                    .await;
                let _ = tokio::fs::remove_dir_all(&staging).await;
            } else if downloaded.is_empty() {
                let _ = tokio::fs::remove_dir_all(&staging).await;
            } else {
                staging_dir = Some(staging);
            }
        } else {
            drop(tui);
        }
    }

    let use_tui = should_use_tui(&args);
    if use_tui && interactive_tui {
        // Combine stale-lock cleanup + `sudo install` + `exec paru` in ONE PTY so sudo
        // caches tty_tickets once for the entire Stage 2 session.
        if downloaded.is_empty() && !Path::new(PACMAN_LOCK_FILE).exists() {
            return run_install_tui(PARU_BIN, &final_args, cfg.fira_code);
        }

        let mut script = String::new();
        if Path::new(PACMAN_LOCK_FILE).exists() {
            script.push_str(
                "if [ -e /var/lib/pacman/db.lck ] && ! pgrep -x pacman >/dev/null 2>&1; then sudo rm -f /var/lib/pacman/db.lck; fi; ",
            );
        }
        if !downloaded.is_empty() {
            script.push_str("sudo install -m 644 -t /var/cache/pacman/pkg");
            for p in &downloaded {
                let escaped = p.to_string_lossy().replace('\'', "'\\''");
                script.push_str(&format!(" '{escaped}'"));
            }
            script.push_str("; ");
        }
        if let Some(ref st) = staging_dir {
            let escaped = st.to_string_lossy().replace('\'', "'\\''");
            script.push_str(&format!("rm -rf '{escaped}'; "));
        }
        script.push_str("exec /usr/bin/paru \"$@\"");

        let mut sh_args = vec!["-c".to_string(), script, "soku".to_string()];
        sh_args.extend(final_args);
        return run_install_tui("/bin/sh", &sh_args, cfg.fira_code);
    }

    let mut cmd = std::process::Command::new(PARU_BIN);
    cmd.args(&final_args);
    if std::env::var_os("CARGO_NET_GIT_FETCH_WITH_CLI").is_none() {
        cmd.env("CARGO_NET_GIT_FETCH_WITH_CLI", "true");
    }
    if std::env::var_os("CARGO_NET_MULTIPLEXING").is_none() {
        cmd.env("CARGO_NET_MULTIPLEXING", "true");
    }
    if std::env::var_os("GIT_CONFIG_COUNT").is_none() {
        cmd.env("GIT_CONFIG_COUNT", "3")
            .env("GIT_CONFIG_KEY_0", "http.version")
            .env("GIT_CONFIG_VALUE_0", "HTTP/2")
            .env("GIT_CONFIG_KEY_1", "fetch.parallel")
            .env("GIT_CONFIG_VALUE_1", "0")
            .env("GIT_CONFIG_KEY_2", "http.postBuffer")
            .env("GIT_CONFIG_VALUE_2", "524288000");
    }
    let err = cmd.exec();
    Err(anyhow::anyhow!("failed to exec {PARU_BIN}: {err}"))
}
