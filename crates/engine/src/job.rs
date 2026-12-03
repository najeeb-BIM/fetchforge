//! One place that turns a URL into a download record and runs it, shared
//! by the desktop app and the bridge so both behave the same way.

use crate::download::{download, probe, DownloadOptions, Progress};
use crate::media::{default_media_filename, detect_kind, download_media, MediaKind};
use crate::state::{DownloadRecord, Status};
use crate::tools::{find_tool, Tool};
use crate::{category_for_filename, generate_download_id, sanitize_filename, validate_url};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Which optional media tools are available with these settings.
pub fn media_tools_available(base: &DownloadOptions) -> (bool, bool) {
    (
        find_tool(Tool::YtDlp, base.ytdlp_path.as_deref()).is_some(),
        find_tool(Tool::Ffmpeg, base.ffmpeg_path.as_deref()).is_some(),
    )
}

fn page_label(url: &str) -> String {
    let host = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_string()))
        .unwrap_or_else(|| "web page".to_string());
    format!("Video from {host}")
}

/// Probe `url` and build the record to queue. Only an invalid URL is an
/// `Err`; a dead link becomes a `Failed` record with the reason, so the
/// user sees it in the list (same behaviour as before).
///
/// * direct files: name from the user, Content-Disposition or URL;
/// * `.m3u8` / `.mpd` (by path or Content-Type): queued as media;
/// * web pages: queued for yt-dlp when it is installed, otherwise
///   refused with an explanation of how to enable it.
pub fn plan_add(
    url: &str,
    filename: Option<String>,
    expected_sha256: Option<String>,
    base: &DownloadOptions,
) -> Result<DownloadRecord, String> {
    let clean = validate_url(url)?;
    let user_name = filename
        .as_deref()
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .map(sanitize_filename);
    let expected = match expected_sha256.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(h) => Some(crate::integrity::normalise_sha256(h).ok_or(
            "The expected SHA-256 must be 64 hexadecimal characters.",
        )?),
        None => None,
    };
    let now = now_unix();
    let mut rec = DownloadRecord {
        id: generate_download_id(),
        url: clean.clone(),
        filename: user_name.clone().unwrap_or_else(|| "download".to_string()),
        destination: base.destination_dir.to_string_lossy().to_string(),
        category: "Other".to_string(),
        status: Status::Queued,
        expected_sha256: expected,
        created_unix: now,
        updated_unix: now,
        ..Default::default()
    };
    let probe_opts = DownloadOptions {
        url: clean.clone(),
        referer: base.referer.clone(),
        user_agent: base.user_agent.clone(),
        ..Default::default()
    };
    let probed = probe(&probe_opts);
    let content_type = probed.as_ref().ok().and_then(|p| p.content_type.clone());
    let kind = detect_kind(&clean, content_type.as_deref());
    let (have_ytdlp, have_ffmpeg) = media_tools_available(base);
    match (kind, probed) {
        (Some(MediaKind::Page), _) if !have_ytdlp => {
            rec.status = Status::Failed;
            rec.error = Some(
                "This link is a web page, not a downloadable file. To download videos from pages such as YouTube, put yt-dlp.exe in the 'tools' folder next to FetchForge (or set its path in settings)."
                    .to_string(),
            );
        }
        (Some(MediaKind::Page), _) => {
            rec.media_kind = Some("page".to_string());
            rec.auto_name = user_name.is_none();
            if rec.auto_name {
                rec.filename = page_label(&clean);
            }
            rec.category = "Video".to_string();
            rec.resumable = true;
        }
        (Some(k), _) => {
            // Streams: a failed HEAD probe is not fatal, the manifest
            // request at start-up reports the real error.
            rec.media_kind = Some(k.as_str().to_string());
            rec.filename =
                user_name.unwrap_or_else(|| default_media_filename(&clean, k, have_ffmpeg));
            rec.category = category_for_filename(&rec.filename).to_string();
            rec.resumable = true;
        }
        (None, Ok(p)) => {
            rec.filename = user_name
                .or(p.filename.as_deref().map(sanitize_filename))
                .unwrap_or_else(|| "download".to_string());
            rec.category = category_for_filename(&rec.filename).to_string();
            rec.total_bytes = p.content_length;
            rec.resumable = p.accept_ranges;
        }
        (None, Err(e)) => {
            rec.status = Status::Failed;
            rec.error = Some(e);
        }
    }
    Ok(rec)
}

/// Options for running `rec`, from the app's base settings.
pub fn options_for(rec: &DownloadRecord, base: &DownloadOptions) -> DownloadOptions {
    let mut opts = base.clone();
    opts.url = rec.url.clone();
    opts.destination_dir = PathBuf::from(&rec.destination);
    opts.filename = if rec.auto_name {
        None
    } else {
        Some(rec.filename.clone())
    };
    opts.expected_sha256 = rec.expected_sha256.clone();
    opts
}

/// Run a queued record to completion, pause or cancel.
pub fn run_record(
    rec: &DownloadRecord,
    base: &DownloadOptions,
    progress: &(dyn Fn(Progress) + Send + Sync),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, String> {
    let opts = options_for(rec, base);
    match rec.media_kind.as_deref().and_then(MediaKind::parse) {
        Some(kind) => download_media(kind, &opts, progress, paused, cancelled),
        None => download(&opts, progress, paused, cancelled),
    }
}

/// Mark `rec` completed at `final_path`: real name, size and SHA-256.
pub fn finish_record(rec: &mut DownloadRecord, final_path: &Path) {
    rec.status = Status::Completed;
    rec.destination = final_path.to_string_lossy().to_string();
    if let Some(name) = final_path.file_name() {
        rec.filename = name.to_string_lossy().to_string();
    }
    if let Ok(meta) = std::fs::metadata(final_path) {
        rec.total_bytes = Some(meta.len());
        rec.downloaded_bytes = meta.len();
    } else {
        rec.downloaded_bytes = rec.total_bytes.unwrap_or(rec.downloaded_bytes);
    }
    rec.sha256 = crate::integrity::sha256_file(final_path).ok();
    rec.speed_bps = 0;
    rec.error = None;
    rec.updated_unix = now_unix();
}
