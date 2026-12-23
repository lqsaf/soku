use std::fs::OpenOptions;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, RANGE, USER_AGENT};
use reqwest::{Client, StatusCode};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;

use crate::tui::TuiRenderer;

const UA: &str = concat!("soku/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone)]
pub struct DownloadTask {
    pub url: String,
    pub dest: PathBuf,
    pub optional: bool,
}

#[derive(Debug, Clone)]
pub struct DownloadResult {
    pub task: DownloadTask,
    pub ok: bool,
    pub bytes_downloaded: u64,
    pub chunks_used: usize,
    pub skipped: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DownloaderConfig {
    pub jobs: usize,
    pub chunks: usize,
    pub min_chunk_size: u64,
    pub timeout_secs: u64,
    pub retries: usize,
    pub show_progress: bool,
    pub fira_code: bool,
}

impl Default for DownloaderConfig {
    fn default() -> Self {
        Self {
            jobs: 5,
            chunks: 16,
            min_chunk_size: 512 * 1024,
            timeout_secs: 30,
            retries: 3,
            show_progress: true,
            fira_code: false,
        }
    }
}

#[derive(Debug, Clone)]
struct ProbeInfo {
    final_url: String,
    content_length: u64,
    supports_range: bool,
}

pub fn build_client(timeout_secs: u64) -> Result<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(timeout_secs))
        .user_agent(UA)
        .tcp_nodelay(true)
        .pool_max_idle_per_host(32)
        .build()
        .context("failed to build HTTP client")
}

async fn probe_url(client: &Client, url: &str) -> Result<Option<ProbeInfo>> {
    let resp = client.head(url).send().await.context("HEAD request failed")?;
    let status = resp.status();

    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }

    if matches!(
        status,
        StatusCode::FORBIDDEN | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
    ) {
        return probe_via_range_get(client, url).await;
    }

    if !status.is_success() {
        bail!("HTTP {} {}", status.as_u16(), status.canonical_reason().unwrap_or(""));
    }

    let final_url = resp.url().to_string();
    let content_length = resp
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let supports_range = resp
        .headers()
        .get(ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase().contains("bytes"))
        .unwrap_or(false);

    Ok(Some(ProbeInfo {
        final_url,
        content_length,
        supports_range,
    }))
}

async fn probe_via_range_get(client: &Client, url: &str) -> Result<Option<ProbeInfo>> {
    let resp = client
        .get(url)
        .header(RANGE, "bytes=0-0")
        .send()
        .await
        .context("Range GET probe failed")?;

    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() && status != StatusCode::PARTIAL_CONTENT {
        bail!("HTTP {} {}", status.as_u16(), status.canonical_reason().unwrap_or(""));
    }

    let final_url = resp.url().to_string();
    if status == StatusCode::PARTIAL_CONTENT
        && let Some(total) = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.rsplit('/').next())
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            return Ok(Some(ProbeInfo {
                final_url,
                content_length: total,
                supports_range: true,
            }));
        }

    let content_length = resp
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);

    Ok(Some(ProbeInfo {
        final_url,
        content_length,
        supports_range: false,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn download_chunk(
    client: Client,
    url: String,
    file: Arc<std::fs::File>,
    start: u64,
    end: u64,
    retries: usize,
    tui: Arc<TuiRenderer>,
    file_idx: Option<usize>,
) -> Result<u64> {
    let expected = end - start + 1;
    let mut written_total: u64 = 0;

    for attempt in 0..=retries {
        let cur_start = start + written_total;
        if cur_start > end {
            return Ok(written_total);
        }

        let res = async {
            let mut resp = client
                .get(&url)
                .header(USER_AGENT, UA)
                .header(RANGE, format!("bytes={cur_start}-{end}"))
                .send()
                .await
                .context("chunk GET failed")?;

            let status = resp.status();
            if status != StatusCode::PARTIAL_CONTENT && !(status == StatusCode::OK && cur_start == 0) {
                bail!("unexpected HTTP status {} for range", status.as_u16());
            }

            while written_total < expected {
                tui.wait_if_paused().await;
                match resp.chunk().await.context("chunk stream read failed")? {
                    Some(bytes) => {
                        let remaining = (expected - written_total) as usize;
                        let slice = if bytes.len() > remaining {
                            &bytes[..remaining]
                        } else {
                            &bytes[..]
                        };
                        let offset = start + written_total;
                        let file_ref = Arc::clone(&file);
                        let owned = slice.to_vec();
                        let len = owned.len() as u64;
                        tokio::task::spawn_blocking(move || file_ref.write_all_at(&owned, offset))
                            .await
                            .context("pwrite task panicked")?
                            .context("pwrite failed")?;
                        written_total += len;
                        if let Some(idx) = file_idx {
                            tui.add_bytes(idx, len);
                        }
                    }
                    None => break,
                }
            }

            if written_total != expected {
                bail!("short read on chunk {start}-{end}: {written_total}/{expected}");
            }
            Ok(())
        }
        .await;

        match res {
            Ok(()) => return Ok(written_total),
            Err(err) => {
                if attempt >= retries {
                    return Err(err);
                }
                tokio::time::sleep(Duration::from_millis(250 * (attempt as u64 + 1))).await;
            }
        }
    }

    Ok(written_total)
}

async fn download_single_stream(
    client: &Client,
    url: &str,
    part_path: &PathBuf,
    retries: usize,
    tui: &TuiRenderer,
    file_idx: Option<usize>,
) -> Result<u64> {
    for attempt in 0..=retries {
        let mut written: u64 = 0;
        let res = async {
            let mut resp = client
                .get(url)
                .header(USER_AGENT, UA)
                .send()
                .await
                .context("GET failed")?;
            let status = resp.status();
            if !status.is_success() {
                bail!("HTTP {} {}", status.as_u16(), status.canonical_reason().unwrap_or(""));
            }

            let mut out = tokio::fs::File::create(part_path)
                .await
                .context("failed to create .part file")?;
            while let Some(chunk) = resp.chunk().await.context("stream read failed")? {
                tui.wait_if_paused().await;
                out.write_all(&chunk).await.context("write failed")?;
                let len = chunk.len() as u64;
                written += len;
                if let Some(idx) = file_idx {
                    tui.add_bytes(idx, len);
                }
            }
            out.flush().await.context("flush failed")?;
            Ok(())
        }
        .await;

        match res {
            Ok(()) => return Ok(written),
            Err(err) => {
                if written > 0
                    && let Some(idx) = file_idx {
                        tui.reset_file(idx);
                    }
                if attempt >= retries {
                    return Err(err);
                }
                tokio::time::sleep(Duration::from_millis(250 * (attempt as u64 + 1))).await;
            }
        }
    }
    Ok(0)
}

pub async fn download_one(
    client: Client,
    task: DownloadTask,
    cfg: &DownloaderConfig,
    tui: Arc<TuiRenderer>,
) -> DownloadResult {
    tui.wait_if_paused().await;
    let fname = task
        .dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string();

    if let Ok(meta) = tokio::fs::metadata(&task.dest).await
        && meta.len() > 0 {
            if !task.optional {
                let idx = tui.register_file(fname, meta.len(), 1);
                tui.finish_file(idx, true, true);
            }
            return DownloadResult {
                task,
                ok: true,
                bytes_downloaded: 0,
                chunks_used: 1,
                skipped: true,
                error: None,
            };
        }

    if let Some(parent) = task.dest.parent()
        && let Err(e) = tokio::fs::create_dir_all(parent).await {
            return DownloadResult {
                task,
                ok: false,
                bytes_downloaded: 0,
                chunks_used: 1,
                skipped: false,
                error: Some(format!("mkdir failed: {e}")),
            };
        }

    let probe = match probe_url(&client, &task.url).await {
        Ok(Some(p)) => p,
        Ok(None) => {
            if task.optional {
                return DownloadResult {
                    task,
                    ok: true,
                    bytes_downloaded: 0,
                    chunks_used: 1,
                    skipped: true,
                    error: None,
                };
            }
            let idx = tui.register_file(fname, 0, 1);
            tui.finish_file(idx, false, false);
            return DownloadResult {
                task,
                ok: false,
                bytes_downloaded: 0,
                chunks_used: 1,
                skipped: false,
                error: Some("HTTP 404 Not Found".to_string()),
            };
        }
        Err(e) => {
            if !task.optional {
                let idx = tui.register_file(fname, 0, 1);
                tui.finish_file(idx, false, false);
            }
            return DownloadResult {
                task,
                ok: false,
                bytes_downloaded: 0,
                chunks_used: 1,
                skipped: false,
                error: Some(e.to_string()),
            };
        }
    };

    let use_chunked = probe.supports_range
        && cfg.chunks > 1
        && probe.content_length >= cfg.min_chunk_size.saturating_mul(2);
    let chunk_count = if use_chunked {
        ((probe.content_length / cfg.min_chunk_size) as usize).clamp(2, cfg.chunks)
    } else {
        1
    };

    let file_idx = if task.optional {
        None
    } else {
        Some(tui.register_file(fname.clone(), probe.content_length, chunk_count))
    };
    let part_path = task.dest.with_file_name(format!("{fname}.part"));

    let res: Result<u64> = if use_chunked {
        let part_clone = part_path.clone();
        let total_len = probe.content_length;
        let file_res = tokio::task::spawn_blocking(move || -> Result<std::fs::File> {
            let f = OpenOptions::new()
                .create(true)
                .write(true)
                .read(true)
                .truncate(true)
                .open(&part_clone)
                .context("failed to open .part file")?;
            f.set_len(total_len).context("failed to preallocate .part file")?;
            Ok(f)
        })
        .await;

        match file_res {
            Err(e) => Err(anyhow!("open task panicked: {e}")),
            Ok(Err(e)) => Err(e),
            Ok(Ok(f)) => {
                let shared_file = Arc::new(f);
                let chunk_size = probe.content_length / chunk_count as u64;
                let mut handles = Vec::with_capacity(chunk_count);
                for idx in 0..chunk_count {
                    let start = idx as u64 * chunk_size;
                    let end = if idx == chunk_count - 1 {
                        probe.content_length - 1
                    } else {
                        (idx as u64 + 1) * chunk_size - 1
                    };
                    handles.push(tokio::spawn(download_chunk(
                        client.clone(),
                        probe.final_url.clone(),
                        Arc::clone(&shared_file),
                        start,
                        end,
                        cfg.retries,
                        Arc::clone(&tui),
                        file_idx,
                    )));
                }

                let mut total_written: u64 = 0;
                let mut first_err: Option<anyhow::Error> = None;
                for h in handles {
                    match h.await {
                        Ok(Ok(n)) => total_written += n,
                        Ok(Err(e)) if first_err.is_none() => first_err = Some(e),
                        Err(e) if first_err.is_none() => first_err = Some(anyhow!("chunk panicked: {e}")),
                        _ => {}
                    }
                }
                drop(shared_file);
                if let Some(e) = first_err {
                    Err(e)
                } else if total_written != probe.content_length {
                    Err(anyhow!("size mismatch: {total_written} != {}", probe.content_length))
                } else {
                    Ok(total_written)
                }
            }
        }
    } else {
        download_single_stream(
            &client,
            &probe.final_url,
            &part_path,
            cfg.retries,
            &tui,
            file_idx,
        )
        .await
    };

    match res {
        Ok(bytes_downloaded) => {
            if let Err(e) = tokio::fs::rename(&part_path, &task.dest).await {
                let _ = tokio::fs::remove_file(&part_path).await;
                if let Some(idx) = file_idx {
                    tui.finish_file(idx, false, false);
                }
                return DownloadResult {
                    task,
                    ok: false,
                    bytes_downloaded: 0,
                    chunks_used: chunk_count,
                    skipped: false,
                    error: Some(format!("rename failed: {e}")),
                };
            }
            if let Some(idx) = file_idx {
                tui.finish_file(idx, true, false);
            }
            DownloadResult {
                task,
                ok: true,
                bytes_downloaded,
                chunks_used: chunk_count,
                skipped: false,
                error: None,
            }
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&part_path).await;
            if let Some(idx) = file_idx {
                tui.finish_file(idx, false, false);
            }
            DownloadResult {
                task,
                ok: false,
                bytes_downloaded: 0,
                chunks_used: chunk_count,
                skipped: false,
                error: Some(e.to_string()),
            }
        }
    }
}

pub async fn download_many(tasks: Vec<DownloadTask>, cfg: DownloaderConfig) -> Result<Vec<DownloadResult>> {
    if tasks.is_empty() {
        return Ok(Vec::new());
    }

    let tui = Arc::new(TuiRenderer::start(
        tasks.len(),
        cfg.jobs,
        cfg.chunks,
        cfg.show_progress,
        cfg.fira_code,
    ));
    download_many_with_tui(tasks, cfg, tui).await
}

pub async fn download_many_with_tui(
    tasks: Vec<DownloadTask>,
    cfg: DownloaderConfig,
    tui: Arc<TuiRenderer>,
) -> Result<Vec<DownloadResult>> {
    if tasks.is_empty() {
        return Ok(Vec::new());
    }

    let client = build_client(cfg.timeout_secs)?;
    let visible_count = tasks.iter().filter(|t| !t.optional).count().max(1);
    tui.set_total_files(visible_count);

    let sem = Arc::new(Semaphore::new(cfg.jobs.max(1)));
    let mut handles = Vec::with_capacity(tasks.len());
    for task in tasks {
        let permit = sem.clone().acquire_owned().await?;
        let client_c = client.clone();
        let cfg_c = cfg.clone();
        let tui_c = Arc::clone(&tui);
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            download_one(client_c, task, &cfg_c, tui_c).await
        }));
    }

    let mut results = Vec::with_capacity(handles.len());
    for h in handles {
        results.push(h.await.context("download task panicked")?);
    }
    Ok(results)
}
