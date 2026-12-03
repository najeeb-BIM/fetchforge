use crate::filename::{
    filename_from_content_disposition, filename_from_url, sanitize_filename, unique_path,
};
use crate::segplan::Plan;
use crate::validate::validate_url;
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, RANGE};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Probe {
    pub final_url: String,
    pub content_length: Option<u64>,
    pub accept_ranges: bool,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    /// F06: ETag / Last-Modified from the probe, for resume checks.
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// F06: metadata saved next to the .part file so a later resume can
/// tell whether the server file changed since the download started.
/// The sidecar is deleted on success; a stale sidecar is overwritten
/// on a fresh start, so it can never resurrect an old ETag.
#[derive(serde::Serialize, serde::Deserialize)]
struct ResumeMeta {
    url: String,
    etag: Option<String>,
    last_modified: Option<String>,
    total: Option<u64>,
}

fn sidecar_path(part_path: &Path) -> PathBuf {
    part_path.with_file_name(format!(
        "{}.meta",
        part_path.file_name().unwrap_or_default().to_string_lossy()
    ))
}

/// P02 (F07): never write through a symlink. A pre-planted symlink
/// `.part` file used to let a download write into a file outside the
/// download folder (the audit grew an outside file from 17 bytes to
/// 884,753 bytes). `remove_file` on a symlink removes the link itself,
/// never its target, so removing the link and starting fresh is safe.
/// Returns true if a symlink was removed. On Windows, junction
/// behaviour was NOT VERIFIED here; the check is the same
/// `symlink_metadata` call, but a junction is a different reparse
/// point, so Windows junction handling stays an open verification item.
fn remove_symlink(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            eprintln!(
                "FetchForge: ignoring a symlink at {}; it was removed and this download starts fresh, so no data is written through it.",
                path.display()
            );
            std::fs::remove_file(path).is_ok()
        }
        _ => false,
    }
}

fn write_sidecar(part_path: &Path, probe: &Probe) {
    let meta = ResumeMeta {
        url: probe.final_url.clone(),
        etag: probe.etag.clone(),
        last_modified: probe.last_modified.clone(),
        total: probe.content_length,
    };
    if let Ok(s) = serde_json::to_string(&meta) {
        // Same class as the .part itself: never write through a symlink.
        let sidecar = sidecar_path(part_path);
        remove_symlink(&sidecar);
        let _ = std::fs::write(sidecar, s);
    }
}

fn resume_meta_changed(old: &ResumeMeta, probe: &Probe) -> bool {
    // Only treat a change as a mismatch when BOTH old and new values
    // are present and differ. Servers that do not send ETag or
    // Last-Modified consistently fall back to size-only resume, as before.
    if let (Some(o), Some(n)) = (&old.etag, &probe.etag) {
        if o != n {
            return true;
        }
    }
    if let (Some(o), Some(n)) = (&old.last_modified, &probe.last_modified) {
        if o != n {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub url: String,
    pub destination_dir: PathBuf,
    /// Explicit filename; when None it is derived from headers, then URL.
    pub filename: Option<String>,
    /// Connections per download (1..=32). Values above 32 are clamped.
    pub max_segments: usize,
    pub max_retries: u32,
    /// Kilobits per second, None = unlimited. Enforced per download and
    /// shared by all of its connections.
    pub bandwidth_kbps: Option<u64>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    /// If true, place the file in `<dir>/<Category>/` (see category.rs).
    pub organise_by_category: bool,
    /// Optional SHA-256 (hex) the finished file must match. On a mismatch
    /// the file is renamed to `<name>.sha256-mismatch` and the download
    /// fails, so a corrupt file is never reported as completed.
    pub expected_sha256: Option<String>,
    /// Explicit yt-dlp / ffmpeg executables. When None they are looked up
    /// next to the app (`tools\`), in the FetchForge data folder
    /// (`bin\`) and on PATH; see tools.rs.
    pub ytdlp_path: Option<PathBuf>,
    pub ffmpeg_path: Option<PathBuf>,
    /// Highest video height to pick for HLS / DASH / yt-dlp (None = best).
    pub media_max_height: Option<u32>,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            url: String::new(),
            destination_dir: PathBuf::from("."),
            filename: None,
            max_segments: 4,
            max_retries: 3,
            bandwidth_kbps: None,
            referer: None,
            user_agent: None,
            organise_by_category: true,
            expected_sha256: None,
            ytdlp_path: None,
            ffmpeg_path: None,
            media_max_height: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Progress {
    pub downloaded: u64,
    pub total: Option<u64>,
    /// Bytes per second, smoothed over the current run.
    pub bytes_per_sec: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Paused,
    Cancelled,
}

pub(crate) fn client(opts: &DownloadOptions) -> Result<Client, String> {
    client_with_timeout(opts, Duration::from_secs(120))
}

/// `timeout` applies to each connect, read and write operation.
fn client_with_timeout(opts: &DownloadOptions, timeout: Duration) -> Result<Client, String> {
    Client::builder()
        .user_agent(
            opts.user_agent
                .clone()
                .unwrap_or_else(|| "FetchForge/0.1".to_string()),
        )
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(30).min(timeout))
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {e}"))
}

/// HEAD probe (falls back to a ranged GET when HEAD is refused).
/// Never claims resumability: `accept_ranges` reflects the server header.
pub fn probe(opts: &DownloadOptions) -> Result<Probe, String> {
    let url = validate_url(&opts.url)?;
    let c = client(opts)?;
    let mut req = c.head(&url);
    if let Some(r) = &opts.referer {
        req = req.header("Referer", r.clone());
    }
    match req.send() {
        Ok(resp) => {
            let status = resp.status();
            if status.is_success() || status.as_u16() == 206 {
                return Ok(probe_from_response(resp));
            }
            // Some servers reject HEAD; fall through to a ranged GET probe.
            if !(status.as_u16() == 405 || status.as_u16() == 403) {
                return Err(http_error(status.as_u16()));
            }
        }
        Err(_) => { /* fall through to ranged GET */ }
    }
    let mut req = c.get(&url).header(RANGE, "bytes=0-0");
    if let Some(r) = &opts.referer {
        req = req.header("Referer", r.clone());
    }
    let resp = req.send().map_err(|e| friendly_net_error(&e))?;
    if !resp.status().is_success() {
        return Err(http_error(resp.status().as_u16()));
    }
    Ok(probe_from_response(resp))
}

fn probe_from_response(resp: reqwest::blocking::Response) -> Probe {
    let final_url = resp.url().to_string();
    let length = resp
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let ranges = resp
        .headers()
        .get(ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().eq_ignore_ascii_case("bytes"))
        .unwrap_or(false);
    let disp = resp
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok());
    let filename =
        filename_from_content_disposition(disp).or_else(|| filename_from_url(&final_url));
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let last_modified = resp
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    Probe {
        final_url,
        content_length: length,
        accept_ranges: ranges,
        filename,
        content_type,
        etag,
        last_modified,
    }
}

pub(crate) fn http_error(code: u16) -> String {
    match code {
        400 => "Server rejected the request (400)".to_string(),
        401 | 403 => "Access denied by the server (401/403). The link may need sign-in or may have expired.".to_string(),
        404 => "File not found on the server (404)".to_string(),
        416 => "Requested range not satisfiable (416); the file may have changed. Retry from the start.".to_string(),
        429 => "Server rate-limited the request (429). Retry later.".to_string(),
        500..=599 => format!("Server error ({code}). Retry later."),
        _ => format!("HTTP error {code}"),
    }
}

pub(crate) fn friendly_net_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "Connection timed out".to_string()
    } else if e.is_connect() {
        "Could not connect to the server. Check the link and your connection.".to_string()
    } else {
        format!("Network error: {e}")
    }
}

/// Throttle helper: sleep so average throughput stays under `kbps`.
pub(crate) struct Limiter {
    kbps: Option<u64>,
    window_start: Instant,
    window_bytes: u64,
}
impl Limiter {
    pub(crate) fn new(kbps: Option<u64>) -> Self {
        Self {
            kbps,
            window_start: Instant::now(),
            window_bytes: 0,
        }
    }
    pub(crate) fn account(&mut self, n: usize) {
        let Some(kbps) = self.kbps else { return };
        if kbps == 0 {
            return;
        }
        self.window_bytes += n as u64;
        let budget = kbps * 1024 / 8; // bytes per second
        let elapsed = self.window_start.elapsed().as_secs_f64();
        let expected = budget as f64 * elapsed;
        if self.window_bytes as f64 > expected {
            let over = (self.window_bytes as f64 - expected) / budget as f64;
            if over > 0.0 {
                std::thread::sleep(Duration::from_secs_f64(over.min(1.0)));
            }
        }
        if elapsed >= 1.0 {
            self.window_start = Instant::now();
            self.window_bytes = 0;
        }
    }
}

fn check_stop(paused: &AtomicBool, cancelled: &AtomicBool) -> Result<(), StopReason> {
    if cancelled.load(Ordering::Relaxed) {
        return Err(StopReason::Cancelled);
    }
    if paused.load(Ordering::Relaxed) {
        return Err(StopReason::Paused);
    }
    Ok(())
}

/// Download to completion (or pause/cancel). Writes `<final>.part` and
/// renames atomically on success. Resume: if a `.part` file exists and the
/// server supports ranges, downloading continues from its size; otherwise
/// the partial file is discarded and the download restarts, and the caller
/// is never told a non-resumable download was resumed.
///
/// Returns the final path on success, or `Err((message, StopReason))` on
/// pause/cancel so the caller can persist state instead of marking failure.
pub fn download(
    opts: &DownloadOptions,
    progress: &(dyn Fn(Progress) + Send + Sync),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, String> {
    let path = download_http(opts, progress, paused, cancelled)?;
    if let Some(expected) = &opts.expected_sha256 {
        crate::integrity::verify_sha256_or_quarantine(&path, expected)?;
    }
    Ok(path)
}

fn download_http(
    opts: &DownloadOptions,
    progress: &(dyn Fn(Progress) + Send + Sync),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, String> {
    let probe = probe(opts)?;
    let filename = opts
        .filename
        .clone()
        .map(|f| sanitize_filename(&f))
        .or_else(|| probe.filename.clone().map(|f| sanitize_filename(&f)))
        .unwrap_or_else(|| "download".to_string());
    let mut dir = opts.destination_dir.clone();
    if opts.organise_by_category {
        dir = dir.join(crate::category_for_filename(&filename));
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create download folder: {e}"))?;
    let final_path = unique_path(&dir, &filename);
    // If a previous run already produced this exact final name, unique_path
    // moved us on; the .part file belongs to that new name.
    let part_path = final_path.with_extension(format!(
        "{}.part",
        final_path
            .extension()
            .map(|e| e.to_string_lossy().to_string())
            .unwrap_or_default()
    ));
    let part_path = if final_path.extension().is_some() {
        part_path
    } else {
        final_path.with_file_name(format!(
            "{}.part",
            final_path.file_name().unwrap().to_string_lossy()
        ))
    };
    // P02: a pre-planted symlink .part is removed before any size
    // check, open, or rename, so the download can never resume into
    // or write through it. The size check below then sees 0 (fresh).
    remove_symlink(&part_path);

    let total = probe.content_length;
    let mut existing = std::fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
    // F06: if the server file changed since the .part was written,
    // never resume into a mixed file. Restart from 0 with a clear log
    // message (the bridge log is where the user sees it; progress
    // resetting to 0 is the visible UI signal).
    if existing > 0 {
        let sidecar = sidecar_path(&part_path);
        if let Ok(s) = std::fs::read_to_string(&sidecar) {
            if let Ok(old) = serde_json::from_str::<ResumeMeta>(&s) {
                if resume_meta_changed(&old, &probe) {
                    eprintln!("FetchForge: file changed on the server (ETag/Last-Modified no longer match). Restarting this download from the beginning instead of resuming, so the finished file will not mix old and new data.");
                    let _ = std::fs::remove_file(&part_path);
                    let _ = std::fs::remove_file(&sidecar);
                    let _ = std::fs::remove_file(seg_checkpoint_path(&part_path));
                    existing = 0;
                }
            }
        }
        if existing > 0 {
            write_sidecar(&part_path, &probe);
        }
    } else {
        write_sidecar(&part_path, &probe);
    }

    // Segmented resume (ported from Zing's segment checkpointing): a
    // paused or interrupted multi-connection download continues every
    // segment from the bytes that reached disk, instead of starting over.
    // Only used when the pre-allocated part file has exactly the server's
    // size and the checkpoint tiles that size with no gap or overlap.
    if existing > 0 && probe.accept_ranges && opts.max_segments > 1 {
        if let Some(t) = total {
            if existing == t {
                if let Some(plan) = load_seg_checkpoint(&part_path, &probe, t) {
                    let r = download_segmented(
                        opts,
                        &probe,
                        &final_path,
                        &part_path,
                        t,
                        Some(plan),
                        progress,
                        paused,
                        cancelled,
                    );
                    if r.is_ok() {
                        let _ = std::fs::remove_file(sidecar_path(&part_path));
                    }
                    return r;
                }
            }
        }
    }
    // No usable checkpoint: a stale one must never be applied later to a
    // different partial file.
    let _ = std::fs::remove_file(seg_checkpoint_path(&part_path));
    let resumable = probe.accept_ranges && total.is_some_and(|t| existing > 0 && existing < t);

    // Fresh segmented download: only when the server really supports
    // ranges and the size is large enough to be worth splitting. A
    // partial file without a checkpoint is never resumed through the
    // segmented path, because a pre-allocated part file cannot be
    // trusted as a contiguous prefix.
    let use_segments = probe.accept_ranges
        && total.is_some_and(|t| t >= 1_048_576)
        && opts.max_segments > 1
        && existing == 0;
    if use_segments {
        let total = total.unwrap();
        let r = download_segmented(
            opts,
            &probe,
            &final_path,
            &part_path,
            total,
            None,
            progress,
            paused,
            cancelled,
        );
        if r.is_ok() {
            let _ = std::fs::remove_file(sidecar_path(&part_path));
        }
        return r;
    }

    if existing > 0 && !resumable {
        // Stale partial from a non-resumable server: restart honestly.
        let _ = std::fs::remove_file(&part_path);
        let _ = std::fs::remove_file(sidecar_path(&part_path));
        write_sidecar(&part_path, &probe);
    }
    let start_from = if resumable { existing } else { 0 };
    let r = download_single(
        opts,
        &probe,
        &final_path,
        &part_path,
        start_from,
        progress,
        paused,
        cancelled,
    );
    if r.is_ok() {
        let _ = std::fs::remove_file(sidecar_path(&part_path));
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn download_single(
    opts: &DownloadOptions,
    probe: &Probe,
    final_path: &Path,
    part_path: &Path,
    start_from: u64,
    progress: &(dyn Fn(Progress) + Send + Sync),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, String> {
    let mut last_err = String::new();
    for attempt in 0..=opts.max_retries {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1 << attempt.min(4)));
        }
        match download_single_attempt(
            opts, probe, final_path, part_path, start_from, progress, paused, cancelled,
        ) {
            Ok(p) => return Ok(p),
            Err(StopOrError::Stop(reason)) => {
                return Err(match reason {
                    StopReason::Paused => "__PAUSED__".to_string(),
                    StopReason::Cancelled => "__CANCELLED__".to_string(),
                });
            }
            Err(StopOrError::Error(e)) => last_err = e,
        }
    }
    Err(last_err)
}

enum StopOrError {
    Stop(StopReason),
    Error(String),
}

#[allow(clippy::too_many_arguments)]
fn download_single_attempt(
    opts: &DownloadOptions,
    probe: &Probe,
    final_path: &Path,
    part_path: &Path,
    mut downloaded: u64,
    progress: &(dyn Fn(Progress) + Send + Sync),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, StopOrError> {
    // P02: defence in depth for a symlink planted after download()
    // checked. Removing it here also resets the start offset, because
    // the file it pointed at is no longer the download's partial data.
    if remove_symlink(part_path) {
        downloaded = 0;
    }
    let c = client(opts).map_err(StopOrError::Error)?;
    let mut req = c.get(&probe.final_url);
    if downloaded > 0 {
        req = req.header(RANGE, format!("bytes={downloaded}-"));
        // F06: If-Range lets the server itself refuse a resume when
        // the file changed (it returns 200 full, not 206 partial).
        if let Some(etag) = &probe.etag {
            req = req.header("If-Range", etag.clone());
        } else if let Some(lm) = &probe.last_modified {
            req = req.header("If-Range", lm.clone());
        }
    }
    if let Some(r) = &opts.referer {
        req = req.header("Referer", r.clone());
    }
    let mut resp = req
        .send()
        .map_err(|e| StopOrError::Error(friendly_net_error(&e)))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(StopOrError::Error(http_error(status)));
    }
    if downloaded > 0 && status != 206 {
        // Server ignored Range or rejected If-Range: the file changed
        // or ranges are not honoured. Restart from zero rather than
        // corrupting, with a clear message in the log.
        eprintln!("FetchForge: server did not honour the resume (HTTP {status}); restarting this download from the beginning instead of resuming.");
        let _ = std::fs::remove_file(part_path);
        return download_single_attempt(
            opts, probe, final_path, part_path, 0, progress, paused, cancelled,
        );
    }
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .append(downloaded == 0)
        .open(part_path)
        .map_err(|e| StopOrError::Error(format!("Cannot write download file: {e}")))?;
    if downloaded > 0 {
        file.seek(SeekFrom::Start(downloaded))
            .map_err(|e| StopOrError::Error(e.to_string()))?;
    } else {
        // Fresh start: truncate any stale partial.
        file.set_len(0).ok();
    }
    let total = probe.content_length;
    let started = Instant::now();
    let mut limiter = Limiter::new(opts.bandwidth_kbps);
    let mut buf = [0u8; 64 * 1024];
    loop {
        check_stop(paused, cancelled).map_err(StopOrError::Stop)?;
        // Blocking Response implements Read; there is no chunk() on it.
        match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                limiter.account(n);
                file.write_all(&buf[..n])
                    .map_err(|e| StopOrError::Error(format!("Write failed: {e}")))?;
                downloaded += n as u64;
                let secs = started.elapsed().as_secs_f64().max(0.001);
                progress(Progress {
                    downloaded,
                    total,
                    bytes_per_sec: downloaded as f64 / secs,
                });
            }
            Err(e) => return Err(StopOrError::Error(format!("Read failed: {e}"))),
        }
    }
    drop(file);
    if let Some(t) = total {
        let actual = std::fs::metadata(part_path).map(|m| m.len()).unwrap_or(0);
        if actual != t {
            return Err(StopOrError::Error(format!(
                "Incomplete download: got {actual} bytes, expected {t}"
            )));
        }
    }
    std::fs::rename(part_path, final_path)
        .map_err(|e| StopOrError::Error(format!("Could not finish download: {e}")))?;
    Ok(final_path.to_path_buf())
}

/// Checkpoint of a multi-connection download, saved next to the part
/// file as `<part>.segments.json` every 500 ms and on pause.
#[derive(serde::Serialize, serde::Deserialize)]
struct SegCheckpoint {
    version: u32,
    total: u64,
    etag: Option<String>,
    last_modified: Option<String>,
    /// (start, inclusive end, committed) per segment.
    segments: Vec<(u64, u64, u64)>,
}

fn seg_checkpoint_path(part_path: &Path) -> PathBuf {
    part_path.with_file_name(format!(
        "{}.segments.json",
        part_path.file_name().unwrap_or_default().to_string_lossy()
    ))
}

fn load_seg_checkpoint(part_path: &Path, probe: &Probe, total: u64) -> Option<Plan> {
    let path = seg_checkpoint_path(part_path);
    if std::fs::symlink_metadata(&path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let cp: SegCheckpoint = serde_json::from_str(&text).ok()?;
    if cp.version != 1 || cp.total != total {
        return None;
    }
    // Same rule as F06: only a value present on both sides and different
    // means the server file changed.
    if let (Some(o), Some(n)) = (&cp.etag, &probe.etag) {
        if o != n {
            return None;
        }
    }
    if let (Some(o), Some(n)) = (&cp.last_modified, &probe.last_modified) {
        if o != n {
            return None;
        }
    }
    Plan::from_checkpoint(total, &cp.segments)
}

fn save_seg_checkpoint(part_path: &Path, probe: &Probe, plan: &Plan) {
    let cp = SegCheckpoint {
        version: 1,
        total: plan.total,
        etag: probe.etag.clone(),
        last_modified: probe.last_modified.clone(),
        segments: plan.checkpoint(),
    };
    let Ok(text) = serde_json::to_string(&cp) else {
        return;
    };
    let path = seg_checkpoint_path(part_path);
    let tmp = path.with_file_name(format!(
        "{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    // Never write through a symlink (P02), and replace atomically so a
    // crash mid-write leaves the previous checkpoint intact.
    remove_symlink(&tmp);
    remove_symlink(&path);
    if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn sentinel(reason: StopReason) -> String {
    match reason {
        StopReason::Paused => "__PAUSED__".to_string(),
        StopReason::Cancelled => "__CANCELLED__".to_string(),
    }
}

const ABORT: &str = "__ABORT__";

/// Multi-connection download with dynamic work stealing and checkpointed
/// resume (see segplan.rs). Between 2 and 32 connections, from
/// `opts.max_segments`. Every segment response must be exactly the
/// requested range (F01); any segment that still fails after its retries
/// stops the whole download and removes the partial data, so a bad
/// segment can never be marked completed.
#[allow(clippy::too_many_arguments)]
fn download_segmented(
    opts: &DownloadOptions,
    probe: &Probe,
    final_path: &Path,
    part_path: &Path,
    total: u64,
    resume: Option<Plan>,
    progress: &(dyn Fn(Progress) + Send + Sync),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, String> {
    let workers = opts.max_segments.clamp(2, 32);
    // P02: remove a pre-planted symlink first, or set_len would grow
    // the file the link points at (the segmented form of F07).
    remove_symlink(part_path);
    let plan = match resume {
        Some(p) => {
            let len = std::fs::metadata(part_path).map(|m| m.len()).unwrap_or(0);
            if len != total {
                return Err(format!(
                    "Cannot resume: the partial file is {len} bytes, expected {total}. Retry to start again."
                ));
            }
            eprintln!(
                "FetchForge: resuming a {}-segment download from {} of {} bytes.",
                p.segs.len(),
                p.done_bytes(),
                total
            );
            p
        }
        None => {
            // Pre-allocate the part file so segment threads can seek safely.
            let f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(part_path)
                .map_err(|e| format!("Cannot write download file: {e}"))?;
            f.set_len(total).map_err(|e| e.to_string())?;
            Plan::new(total, workers)
        }
    };
    let initial_done = plan.done_bytes();
    let plan = Mutex::new(plan);
    save_seg_checkpoint(part_path, probe, &plan.lock().unwrap());
    let downloaded = AtomicU64::new(initial_done);
    // One shared budget for all connections of this download.
    let limiter = Mutex::new(Limiter::new(opts.bandwidth_kbps));
    let abort = AtomicBool::new(false);
    let mut first_error: Option<String> = None;
    let started = Instant::now();
    // A connection that stalls or drops gives its segment back (see
    // segment_worker); working connections take it over, and if they had
    // already finished, the next round starts fresh connections for what
    // is left. Rounds continue while they make progress.
    let last_transient: Mutex<Option<String>> = Mutex::new(None);
    loop {
        let before_round = plan.lock().unwrap().done_bytes();
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            // Aggregate progress every 100 ms and a checkpoint every 500 ms,
            // so the UI shows a rising total while segments run and a crash
            // loses at most half a second of progress.
            let reporter = scope.spawn(|| {
                let mut tick = 0u32;
                while !done.load(Ordering::Relaxed) {
                    let dl = downloaded.load(Ordering::Relaxed);
                    let secs = started.elapsed().as_secs_f64().max(0.001);
                    progress(Progress {
                        downloaded: dl,
                        total: Some(total),
                        bytes_per_sec: dl.saturating_sub(initial_done) as f64 / secs,
                    });
                    tick += 1;
                    if tick.is_multiple_of(5) {
                        let snapshot = plan.lock().unwrap().clone();
                        save_seg_checkpoint(part_path, probe, &snapshot);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            });
            let mut handles = Vec::new();
            for w in 0..workers {
                let plan = &plan;
                let downloaded = &downloaded;
                let limiter = &limiter;
                let abort = &abort;
                let last_transient = &last_transient;
                handles.push(scope.spawn(move || {
                    segment_worker(
                        w,
                        opts,
                        probe,
                        part_path,
                        total,
                        plan,
                        downloaded,
                        limiter,
                        paused,
                        cancelled,
                        abort,
                        last_transient,
                    )
                }));
            }
            for h in handles {
                match h.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        if first_error.is_none() && e != "__PAUSED__" && e != "__CANCELLED__" {
                            first_error = Some(e);
                        }
                    }
                    Err(_) => {
                        if first_error.is_none() {
                            first_error = Some("A download segment thread failed".to_string());
                        }
                    }
                }
            }
            done.store(true, Ordering::Relaxed);
            let _ = reporter.join();
        });
        let p = plan.lock().unwrap();
        if first_error.is_some()
            || p.is_complete()
            || paused.load(Ordering::Relaxed)
            || cancelled.load(Ordering::Relaxed)
            || p.done_bytes() == before_round
        {
            break;
        }
        drop(p);
        // Fresh owners for the next round.
        plan.lock().unwrap().release_all();
    }
    let plan = plan.into_inner().unwrap_or_else(|p| p.into_inner());
    if cancelled.load(Ordering::Relaxed) {
        let _ = std::fs::remove_file(part_path);
        let _ = std::fs::remove_file(seg_checkpoint_path(part_path));
        return Err("__CANCELLED__".to_string());
    }
    if let Some(e) = first_error {
        // F01 (Q5, strict): a bad segment must not leave partial data
        // that could later be mistaken for a good download. The part
        // file and its checkpoint are removed; never marked Completed.
        let _ = std::fs::remove_file(part_path);
        let _ = std::fs::remove_file(seg_checkpoint_path(part_path));
        return Err(e);
    }
    if paused.load(Ordering::Relaxed) && !plan.is_complete() {
        save_seg_checkpoint(part_path, probe, &plan);
        return Err("__PAUSED__".to_string());
    }
    if !plan.is_complete() {
        if let Some(e) = last_transient
            .into_inner()
            .unwrap_or_else(|p| p.into_inner())
        {
            // Network trouble, not bad data: keep what is on disk so
            // Resume continues from the checkpoint instead of from zero.
            save_seg_checkpoint(part_path, probe, &plan);
            return Err(format!(
                "Download stopped by a network problem ({e}). {} of {total} bytes are saved; press Resume to continue.",
                plan.done_bytes()
            ));
        }
    }
    let actual = std::fs::metadata(part_path).map(|m| m.len()).unwrap_or(0);
    if !plan.is_complete() || actual != total {
        let _ = std::fs::remove_file(part_path);
        let _ = std::fs::remove_file(seg_checkpoint_path(part_path));
        return Err(format!(
            "Incomplete download: got {} of {total} bytes in the segments",
            plan.done_bytes()
        ));
    }
    let secs = started.elapsed().as_secs_f64().max(0.001);
    progress(Progress {
        downloaded: total,
        total: Some(total),
        bytes_per_sec: (total - initial_done) as f64 / secs,
    });
    std::fs::rename(part_path, final_path)
        .map_err(|e| format!("Could not finish download: {e}"))?;
    let _ = std::fs::remove_file(seg_checkpoint_path(part_path));
    Ok(final_path.to_path_buf())
}

fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (s, e) = range.split_once('-')?;
    Some((s.parse().ok()?, e.parse().ok()?, total.parse().ok()?))
}

/// One connection: claim a segment (or steal half of the slowest one),
/// download it, repeat until no work is left.
#[allow(clippy::too_many_arguments)]
fn segment_worker(
    worker: usize,
    opts: &DownloadOptions,
    probe: &Probe,
    part_path: &Path,
    total: u64,
    plan: &Mutex<Plan>,
    downloaded: &AtomicU64,
    limiter: &Mutex<Limiter>,
    paused: &AtomicBool,
    cancelled: &AtomicBool,
    abort: &AtomicBool,
    last_transient: &Mutex<Option<String>>,
) -> Result<(), String> {
    // 30 s per read: a connection the server never feeds (many servers
    // allow only a few connections per client) is noticed quickly.
    let c = client_with_timeout(opts, Duration::from_secs(30))?;
    // P02: a segment worker must never write through a symlink planted
    // mid-download. Removing it here would corrupt the other segments,
    // so fail instead; the caller deletes the part file on any error.
    if std::fs::symlink_metadata(part_path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        abort.store(true, Ordering::Relaxed);
        return Err(
            "Download stopped: a symlink was found at the partial file, so no data was written through it."
                .to_string(),
        );
    }
    let mut file = OpenOptions::new()
        .write(true)
        .open(part_path)
        .map_err(|e| format!("Cannot write segment: {e}"))?;
    loop {
        if abort.load(Ordering::Relaxed) {
            return Ok(());
        }
        check_stop(paused, cancelled).map_err(sentinel)?;
        let idx = match plan.lock().unwrap().claim(worker) {
            Some(i) => i,
            None => return Ok(()),
        };
        let mut last_err = String::new();
        let mut finished = false;
        for attempt in 0..=opts.max_retries {
            if attempt > 0 {
                plan.lock().unwrap().rewind(idx);
                // Back off, but react to pause / cancel at once.
                let until = Instant::now() + Duration::from_secs(1 << attempt.min(4));
                while Instant::now() < until {
                    if abort.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    if let Err(r) = check_stop(paused, cancelled) {
                        return Err(sentinel(r));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            match fetch_segment(
                &c, opts, probe, &mut file, total, idx, plan, downloaded, limiter, paused,
                cancelled, abort,
            ) {
                Ok(()) => {
                    finished = true;
                    break;
                }
                Err(e) if e == ABORT => return Ok(()),
                Err(e) if e == "__PAUSED__" || e == "__CANCELLED__" => {
                    plan.lock().unwrap().rewind(idx);
                    return Err(e);
                }
                Err(e) => last_err = e,
            }
        }
        if !finished {
            // A network failure (stall, timeout, refused connection, 429 /
            // 5xx) is not fatal: give the segment back so another
            // connection (or the next round) finishes it. A wrong or
            // malformed response (F01) always stops the download.
            if is_transient(&last_err) {
                eprintln!("FetchForge: one connection gave up ({last_err}); another connection will continue its part.");
                plan.lock().unwrap().release(idx);
                *last_transient.lock().unwrap() = Some(last_err);
                return Ok(());
            }
            abort.store(true, Ordering::Relaxed);
            return Err(last_err);
        }
    }
}

/// Errors a different connection may well not hit (see segment_worker).
fn is_transient(e: &str) -> bool {
    e.starts_with("Connection timed out")
        || e.starts_with("Could not connect")
        || e.starts_with("Network error")
        || e.starts_with("Read failed")
        || e.contains("(429)")
        || e.starts_with("Server error (")
}

#[allow(clippy::too_many_arguments)]
fn fetch_segment(
    c: &Client,
    opts: &DownloadOptions,
    probe: &Probe,
    file: &mut std::fs::File,
    total: u64,
    idx: usize,
    plan: &Mutex<Plan>,
    downloaded: &AtomicU64,
    limiter: &Mutex<Limiter>,
    paused: &AtomicBool,
    cancelled: &AtomicBool,
    abort: &AtomicBool,
) -> Result<(), String> {
    let (start, end) = plan.lock().unwrap().range(idx);
    if start > end {
        return Ok(());
    }
    check_stop(paused, cancelled).map_err(sentinel)?;
    let mut req = c
        .get(&probe.final_url)
        .header(RANGE, format!("bytes={start}-{end}"));
    // If-Range with a strong ETag: if the file changed, the server sends
    // 200 instead of 206 and this segment fails instead of mixing data.
    if let Some(etag) = probe.etag.as_deref().filter(|e| !e.starts_with("W/")) {
        req = req.header("If-Range", etag.to_string());
    }
    if let Some(r) = &opts.referer {
        req = req.header("Referer", r.clone());
    }
    let mut resp = req.send().map_err(|e| friendly_net_error(&e))?;
    let code = resp.status().as_u16();
    if code == 429 || (500..600).contains(&code) {
        return Err(http_error(code));
    }
    if code != 206 {
        return Err(format!(
            "Server did not send the requested part of this download (HTTP {} instead of the requested range). The download was stopped and will not be marked as completed.",
            resp.status()
        ));
    }
    // F01: verify Content-Range equals the requested range, exactly.
    let cr_header = resp
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let (cs, ce, ctotal) = match cr_header.as_deref().and_then(parse_content_range) {
        Some(v) => v,
        None => {
            return Err(format!(
                "Server did not say which part of the file it sent for part {start}-{end} (missing or unreadable Content-Range). The download was stopped and will not be marked as completed."
            ));
        }
    };
    if cs != start || ce != end || ctotal != total {
        return Err(format!(
            "Server sent the wrong part of this download: it said bytes {cs}-{ce}/{ctotal}, but part {start}-{end} of {total} bytes was requested. The download was stopped and the partial file was removed, so it will not be marked as completed."
        ));
    }
    let has_length = resp.headers().contains_key("content-length");
    let expected = end - start + 1;
    let mut received: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    while received < expected {
        if abort.load(Ordering::Relaxed) {
            return Err(ABORT.to_string());
        }
        check_stop(paused, cancelled).map_err(sentinel)?;
        let want = ((expected - received) as usize).min(buf.len());
        let n = match resp.read(&mut buf[..want]) {
            Ok(0) => {
                return Err(format!(
                    "Server sent only {received} bytes for part {start}-{end} (expected {expected}). The download was stopped and the partial file was removed, so it will not be marked as completed."
                ));
            }
            Ok(n) => n as u64,
            Err(e) => return Err(format!("Read failed: {e}")),
        };
        received += n;
        let (off, allowed) = plan.lock().unwrap().reserve(idx, n);
        if allowed > 0 {
            limiter.lock().unwrap().account(allowed as usize);
            file.seek(SeekFrom::Start(off))
                .map_err(|e| format!("Write failed: {e}"))?;
            file.write_all(&buf[..allowed as usize])
                .map_err(|e| format!("Write failed: {e}"))?;
            plan.lock().unwrap().commit(idx, off + allowed);
            downloaded.fetch_add(allowed, Ordering::Relaxed);
        }
        if allowed < n {
            // Another connection took over the tail of this segment
            // (work stealing). Everything up to the new end is written.
            return Ok(());
        }
    }
    // If the server declared a length, one more read must be EOF;
    // extra bytes mean the server sent more than the segment.
    if has_length {
        match resp.read(&mut buf) {
            Ok(0) => {}
            Ok(_) => {
                return Err(format!(
                    "Server sent extra data for part {start}-{end} (more than {expected} bytes). The download was stopped and the partial file was removed, so it will not be marked as completed."
                ));
            }
            Err(e) => return Err(format!("Read failed: {e}")),
        }
    }
    Ok(())
}

/// Decode a `__PAUSED__` / `__CANCELLED__` sentinel into a StopReason.
pub fn stop_reason(err: &str) -> Option<StopReason> {
    match err {
        "__PAUSED__" => Some(StopReason::Paused),
        "__CANCELLED__" => Some(StopReason::Cancelled),
        _ => None,
    }
}
