use std::collections::HashMap;
use std::sync::Arc;

use soku::downloader::{DownloadTask, DownloaderConfig, download_many};
use soku::paru_wrapper::{extract_sync_targets, should_prefetch, should_use_tui};
use soku::tui::TuiRenderer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn start_test_server(payloads: HashMap<String, Vec<u8>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let payloads = Arc::new(payloads);

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let payloads = Arc::clone(&payloads);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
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
                let path = parts.next().unwrap_or("/");

                if let Some(rest) = path.strip_prefix("/redirect/") {
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: /{rest}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    return;
                }

                let key = path.trim_start_matches('/');
                let Some(data) = payloads.get(key) else {
                    let _ = socket
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                };

                let no_range = key.starts_with("no-range/");
                let mut range_hdr: Option<&str> = None;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("Range") {
                            range_hdr = Some(v.trim());
                        }
                }

                if method == "HEAD" {
                    let accept = if no_range { "" } else { "Accept-Ranges: bytes\r\n" };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{accept}Connection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    return;
                }

                if !no_range
                    && let Some(r) = range_hdr.and_then(|v| v.strip_prefix("bytes="))
                        && let Some((s, e)) = r.split_once('-') {
                            let start: usize = s.parse().unwrap_or(0);
                            let end: usize = e
                                .parse()
                                .unwrap_or_else(|_| data.len().saturating_sub(1))
                                .min(data.len().saturating_sub(1));
                            let slice = &data[start..=end];
                            let hdr = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                data.len(),
                                slice.len()
                            );
                            let _ = socket.write_all(hdr.as_bytes()).await;
                            let _ = socket.write_all(slice).await;
                            return;
                        }

                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = socket.write_all(hdr.as_bytes()).await;
                let _ = socket.write_all(data).await;
            });
        }
    });

    port
}

#[tokio::test]
async fn test_chunked_parallel_and_fallback() {
    let big_data: Vec<u8> = (0..(2 * 1024 * 1024 + 1337))
        .map(|i| ((i * 31 + 7) % 256) as u8)
        .collect();
    let small_data = b"small-file-payload-".repeat(120);

    let mut payloads = HashMap::new();
    payloads.insert("big.pkg.tar.zst".to_string(), big_data.clone());
    payloads.insert("no-range/small.pkg.tar.zst".to_string(), small_data.clone());

    let port = start_test_server(payloads).await;
    let tmp = std::env::temp_dir().join(format!("soku-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let tasks = vec![
        DownloadTask {
            url: format!("http://127.0.0.1:{port}/redirect/big.pkg.tar.zst"),
            dest: tmp.join("big.pkg.tar.zst"),
            optional: false,
        },
        DownloadTask {
            url: format!("http://127.0.0.1:{port}/big.pkg.tar.zst.sig"),
            dest: tmp.join("big.pkg.tar.zst.sig"),
            optional: true,
        },
        DownloadTask {
            url: format!("http://127.0.0.1:{port}/no-range/small.pkg.tar.zst"),
            dest: tmp.join("small.pkg.tar.zst"),
            optional: false,
        },
    ];

    let cfg = DownloaderConfig {
        jobs: 3,
        chunks: 8,
        min_chunk_size: 256 * 1024,
        show_progress: false,
        ..Default::default()
    };

    let results = download_many(tasks, cfg).await.unwrap();
    assert_eq!(results.len(), 3);
    assert!(results[0].ok, "{:?}", results[0].error);
    assert_eq!(results[0].chunks_used, 8);
    assert_eq!(std::fs::read(tmp.join("big.pkg.tar.zst")).unwrap(), big_data);

    assert!(results[1].ok);
    assert!(results[1].skipped);

    assert!(results[2].ok, "{:?}", results[2].error);
    assert_eq!(results[2].chunks_used, 1);
    assert_eq!(std::fs::read(tmp.join("small.pkg.tar.zst")).unwrap(), small_data);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn test_paru_arg_parsing() {
    assert!(should_prefetch(&[]));
    assert!(should_prefetch(&["-Syu".into()]));
    assert!(should_prefetch(&["-S".into(), "ripgrep".into()]));
    assert!(!should_prefetch(&["-Ss".into(), "ripgrep".into()]));
    assert!(!should_prefetch(&["-Qi".into(), "bash".into()]));
    assert!(!should_prefetch(&["-Rns".into(), "bash".into()]));
    assert!(!should_prefetch(&["-Sp".into(), "bash".into()]));

    assert!(should_use_tui(&[]));
    assert!(should_use_tui(&["-Syu".into()]));
    assert!(should_use_tui(&["-Rns".into(), "bash".into()]));
    assert!(should_use_tui(&["-U".into(), "pkg.tar.zst".into()]));
    assert!(should_use_tui(&["-Sc".into()]));
    assert!(should_use_tui(&["-D".into(), "--asexplicit".into(), "git".into()]));
    assert!(!should_use_tui(&["-Ss".into(), "ripgrep".into()]));
    assert!(!should_use_tui(&["-Qi".into(), "bash".into()]));
    assert!(!should_use_tui(&["-V".into()]));
    assert!(!should_use_tui(&["--help".into()]));

    let args: Vec<String> = vec!["-S", "--noconfirm", "--ignore", "linux", "vim", "git"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(extract_sync_targets(&args), vec!["vim", "git"]);
}

#[test]
fn test_tui_lifecycle_and_tracking() {
    let tui = TuiRenderer::start(2, 5, 16, false, false);
    let idx1 = tui.register_file("linux-6.12.pkg.tar.zst".into(), 1024 * 1024, 16);
    tui.add_bytes(idx1, 512 * 1024);
    tui.finish_file(idx1, true, false);
    let idx2 = tui.register_file("mesa.pkg.tar.zst".into(), 2048, 1);
    tui.finish_file(idx2, true, true);
}
