use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use soku::config::{AppConfig, config_path, is_interactive, load_from_path};
use soku::downloader::{DownloadTask, download_many, download_many_with_tui};
use soku::install_tui::run_install_tui;
use soku::paru_wrapper::run_paru;
use soku::setup_tui::run_tui_setup_wizard;
use soku::tui::TuiRenderer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn load_or_default() -> AppConfig {
    config_path()
        .ok()
        .and_then(|p| load_from_path(&p).ok().flatten())
        .unwrap_or_default()
}

async fn cmd_dl(args: &[String]) -> Result<i32> {
    let mut cfg = load_or_default().to_downloader_config();
    cfg.jobs = 1;
    if std::env::var("SOKU_IN_STAGE2").ok().as_deref() == Some("1") {
        // Avoid nested alternate-screen TUI when makepkg invokes `soku dl` inside Stage 2 PTY
        cfg.show_progress = false;
    }

    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--chunks" if i + 1 < args.len() => {
                cfg.chunks = args[i + 1].parse().unwrap_or(cfg.chunks).max(1);
                i += 1;
            }
            s if s.starts_with('-') => bail!("unknown flag: {s}"),
            s => positional.push(s.to_string()),
        }
        i += 1;
    }

    if positional.len() != 2 {
        bail!("usage: soku dl [--chunks N] <url> <output>");
    }

    let results = download_many(
        vec![DownloadTask {
            url: positional[0].clone(),
            dest: PathBuf::from(&positional[1]),
            optional: false,
        }],
        cfg,
    )
    .await?;

    Ok(if results.first().map(|r| r.ok).unwrap_or(false) {
        0
    } else {
        1
    })
}

async fn cmd_xfer(args: &[String]) -> Result<i32> {
    if args.len() < 2 {
        bail!("usage: soku xfer <url> <output>");
    }
    let mut cfg = load_or_default().to_downloader_config();
    cfg.jobs = 1;

    let results = download_many(
        vec![DownloadTask {
            url: args[0].clone(),
            dest: PathBuf::from(&args[1]),
            optional: false,
        }],
        cfg,
    )
    .await?;
    Ok(if results.first().map(|r| r.ok).unwrap_or(false) {
        0
    } else {
        1
    })
}

fn strip_marker_block(text: &str, start_marker: &str, end_marker: &str) -> String {
    if let (Some(s_idx), Some(e_idx)) = (text.find(start_marker), text.find(end_marker)) {
        let before = text[..s_idx].trim_end();
        let after = text[e_idx + end_marker.len()..].trim_start();
        match (before.is_empty(), after.is_empty()) {
            (true, true) => String::new(),
            (true, false) => after.to_string(),
            (false, true) => before.to_string(),
            (false, false) => format!("{before}\n{after}"),
        }
    } else {
        text.to_string()
    }
}

fn cmd_install_config() -> Result<i32> {
    let home = std::env::var("HOME")?;
    let bin_path = std::env::current_exe()
        .ok()
        .filter(|p| !p.to_string_lossy().contains("/target/"))
        .unwrap_or_else(|| PathBuf::from("soku"));
    let bin_str = bin_path.to_string_lossy();
    let makepkg_conf = PathBuf::from(&home).join(".makepkg.conf");

    let block = format!(
        "\n# >>> soku DLAGENTS >>>\n\
         DLAGENTS=('file::/usr/bin/curl -qgC - -o %o %u'\n\
                   'ftp::/usr/bin/curl -qgfC - --ftp-pasv --retry 3 --retry-delay 3 -o %o %u'\n\
                   'http::{bin_str} dl %u %o'\n\
                   'https::{bin_str} dl %u %o'\n\
                   'rsync::/usr/bin/rsync --no-motd -z %u %o'\n\
                   'scp::/usr/bin/scp -C %u %o')\n\
         # <<< soku DLAGENTS <<<\n"
    );

    let mut existing = std::fs::read_to_string(&makepkg_conf).unwrap_or_default();
    existing = strip_marker_block(&existing, "# >>> paru-turbo DLAGENTS >>>", "# <<< paru-turbo DLAGENTS <<<");
    existing = strip_marker_block(&existing, "# >>> nami DLAGENTS >>>", "# <<< nami DLAGENTS <<<");

    let start_marker = "# >>> soku DLAGENTS >>>";
    let end_marker = "# <<< soku DLAGENTS <<<";

    let new_content = if let (Some(s_idx), Some(e_idx)) = (existing.find(start_marker), existing.find(end_marker)) {
        let before = existing[..s_idx].trim_end();
        let after = existing[e_idx + end_marker.len()..].trim_start();
        let mut out = String::new();
        if !before.is_empty() {
            out.push_str(before);
            out.push('\n');
        }
        out.push_str(block.trim_start_matches('\n'));
        if !after.is_empty() {
            out.push('\n');
            out.push_str(after);
        }
        out
    } else if existing.trim().is_empty() {
        block.trim_start_matches('\n').to_string()
    } else {
        format!("{}\n{}", existing.trim_end(), block)
    };

    std::fs::write(&makepkg_conf, new_content)?;
    println!("Updated {}", makepkg_conf.display());
    Ok(0)
}

fn cmd_setup() -> Result<i32> {
    let path = config_path()?;
    let existing = load_from_path(&path)?;
    let (_, configure_makepkg, saved) = run_tui_setup_wizard(existing, &path)?;
    if saved && configure_makepkg {
        let _ = cmd_install_config();
    }
    Ok(0)
}

fn cmd_show_config() -> Result<i32> {
    let path = config_path()?;
    println!("Config path: {}", path.display());
    match load_from_path(&path)? {
        Some(cfg) => print!("\n{}", cfg.serialize()),
        None => println!("Config file does not exist yet. Run `soku setup` to create it."),
    }
    Ok(0)
}

async fn cmd_demo() -> Result<i32> {
    let cfg = load_or_default().to_downloader_config();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    // Local throttled Range-capable HTTP server for realistic demo
    let packages: [(&str, usize); 8] = [
        ("linux-6.12.6-arch1-1-x86_64.pkg.tar.zst", 6 * 1024 * 1024),
        ("mesa-1:24.3.2-1-x86_64.pkg.tar.zst", 4 * 1024 * 1024),
        ("firefox-133.0.3-1-x86_64.pkg.tar.zst", 5 * 1024 * 1024),
        ("rust-1:1.83.0-1-x86_64.pkg.tar.zst", 4 * 1024 * 1024),
        ("llvm-libs-18.1.8-5-x86_64.pkg.tar.zst", 3 * 1024 * 1024),
        ("qt6-base-6.8.1-1-x86_64.pkg.tar.zst", 3 * 1024 * 1024),
        ("git-2.47.1-1-x86_64.pkg.tar.zst", 2 * 1024 * 1024),
        ("ripgrep-14.1.1-1-x86_64.pkg.tar.zst", 1536 * 1024),
    ];

    let sizes: std::collections::HashMap<String, usize> = packages
        .iter()
        .map(|(n, sz)| ((*n).to_string(), *sz))
        .collect();
    let sizes = Arc::new(sizes);

    let server_handle = tokio::spawn(async move {
        let block = vec![b'A'; 64 * 1024];
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let sizes = Arc::clone(&sizes);
            let block = block.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 2048];
                let Ok(n) = socket.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let mut lines = req.lines();
                let first = lines.next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let key = parts.next().unwrap_or("/").trim_start_matches('/');
                let Some(&total_len) = sizes.get(key) else {
                    let _ = socket
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                };

                let mut range_hdr: Option<&str> = None;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("Range") {
                            range_hdr = Some(v.trim());
                        }
                }

                if method == "HEAD" {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total_len}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    return;
                }

                let (start, end) = if let Some(r) = range_hdr.and_then(|v| v.strip_prefix("bytes=")) {
                    if let Some((s, e)) = r.split_once('-') {
                        let st: usize = s.parse().unwrap_or(0);
                        let en: usize = e.parse().unwrap_or(total_len - 1).min(total_len - 1);
                        (st, en)
                    } else {
                        (0, total_len - 1)
                    }
                } else {
                    (0, total_len - 1)
                };

                let len = end - start + 1;
                let hdr = if range_hdr.is_some() {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total_len}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                    )
                };
                if socket.write_all(hdr.as_bytes()).await.is_err() {
                    return;
                }

                let mut sent = 0;
                while sent < len {
                    let to_send = (len - sent).min(block.len());
                    if socket.write_all(&block[..to_send]).await.is_err() {
                        break;
                    }
                    sent += to_send;
                    tokio::time::sleep(Duration::from_millis(45)).await;
                }
            });
        }
    });

    // Stage 1: Simulated DB sync + parallel chunked download TUI
    let staging = std::env::temp_dir().join(format!("soku-demo-{}", std::process::id()));
    let _ = tokio::fs::create_dir_all(&staging).await;
    {
        let tui = Arc::new(TuiRenderer::start(
            packages.len(),
            cfg.jobs,
            cfg.chunks,
            cfg.show_progress,
            cfg.fira_code,
        ));
        tui.set_status(Some("Synchronizing package databases (demo)…".to_string()));
        tokio::time::sleep(Duration::from_millis(500)).await;
        tui.set_status(Some("core is up to date".to_string()));
        tokio::time::sleep(Duration::from_millis(350)).await;
        tui.set_status(Some("extra is up to date".to_string()));
        tokio::time::sleep(Duration::from_millis(350)).await;
        tui.set_status(None);

        let tasks: Vec<DownloadTask> = packages
            .iter()
            .map(|(name, _)| DownloadTask {
                url: format!("http://127.0.0.1:{port}/{name}"),
                dest: staging.join(name),
                optional: false,
            })
            .collect();
        let _ = download_many_with_tui(tasks, cfg.clone(), tui).await;
    }
    server_handle.abort();
    let _ = tokio::fs::remove_dir_all(&staging).await;

    // Stage 2: Simulated PTY install & build TUI covering all prompt types + scrollable error/build logs
    if cfg.show_progress && is_interactive() {
        let demo_script = r#"
echo ":: Starting full system upgrade (DEMO)..."
echo "resolving dependencies..."
echo ":: There are 2 providers available for vulkan-driver:"
echo "   1) vulkan-radeon  2) vulkan-intel"
printf "Enter a number (default=1): "
read -r provider
echo "Selected provider: ${provider:-1}"
echo ""
echo "looking for conflicting packages..."
echo ""
echo "Packages (8) linux-6.12.6-arch1-1  mesa-1:24.3.2-1  firefox-133.0.3-1  rust-1:1.83.0-1  llvm-libs-18.1.8-5  qt6-base-6.8.1-1  git-2.47.1-1  ripgrep-14.1.1-1"
echo ""
printf ":: Proceed with installation? [Y/n] "
read -r ans
case "$ans" in
  n|N) echo "Installation cancelled (demo)."; exit 0 ;;
esac
for pkg in linux mesa firefox rust llvm-libs qt6-base git ripgrep; do
  echo "(demo) installing $pkg..."
  sleep 0.15
done
echo ":: Building AUR package soku-git..."
for i in 1 2 3 4 5 6 7 8 9 10 11 12; do
  echo "   Compiling module_$i v0.1.$i (/tmp/makepkg/soku-git/src/module_$i/src/lib.rs)"
  sleep 0.1
done
echo "warning: sample compiler warning in src/example.rs:42:13 — unused variable (try dragging mouse up to select & copy this whole block!)"
echo "   --> src/example.rs:42:13"
echo "    |"
echo " 42 |     let sample_long_identifier_for_wrapping_and_copy_testing = 123456789;"
echo "    |         ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^"
echo "   Finished release [optimized] target(s) in 4.20s"
printf ":: Remove make dependencies after install? [y/N] "
read -r clean_ans
echo "Cleanup choice: ${clean_ans:-N}"
echo ":: Demo complete!"
sleep 1
"#;
        return run_install_tui(
            "/bin/sh",
            &["-c".to_string(), demo_script.to_string()],
            cfg.fira_code,
        );
    }

    Ok(0)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("dl") => cmd_dl(&args[1..]).await?,
        Some("xfer") => cmd_xfer(&args[1..]).await?,
        Some("install-config") => cmd_install_config()?,
        Some("setup") => cmd_setup()?,
        Some("config") => cmd_show_config()?,
        Some("demo") => cmd_demo().await?,
        _ => {
            let path = config_path()?;
            let app_cfg = match load_from_path(&path)? {
                Some(c) => c,
                None if is_interactive() => {
                    let (c, configure_makepkg, saved) = run_tui_setup_wizard(None, &path)?;
                    if saved && configure_makepkg {
                        let _ = cmd_install_config();
                    }
                    c
                }
                None => AppConfig::default(),
            };
            run_paru(args, app_cfg.to_downloader_config()).await?
        }
    };
    std::process::exit(code);
}
