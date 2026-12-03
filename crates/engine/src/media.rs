//! Media streams and video pages.
//!
//! * HLS (.m3u8): best variant (or the highest up to `media_max_height`),
//!   separate audio renditions, fMP4 init sections, byte ranges, clear
//!   AES-128 decryption, parallel segment fetch and segment-level resume.
//! * DASH (.mpd): best video + best audio from SegmentTemplate,
//!   SegmentTimeline, SegmentList or single-file representations.
//! * Video pages (YouTube and the other sites yt-dlp supports) through
//!   a user-installed yt-dlp.
//! * Separate video and audio are combined losslessly with a
//!   user-installed ffmpeg (`-c copy`), and HLS `.ts` output is remuxed
//!   to `.mp4` when ffmpeg is available.
//!
//! Ported from Zing's media pipeline (MIT, github.com/dxniyvl/Zing).
//! DRM is never bypassed: Widevine, PlayReady, FairPlay, SAMPLE-AES and
//! any DASH ContentProtection are refused with a plain explanation.

use crate::dash::{self, TrackKind};
use crate::download::{client, friendly_net_error, http_error, DownloadOptions, Limiter, Progress};
use crate::filename::{sanitize_filename, unique_path};
use crate::hls;
use crate::mediajobs::{self, Job};
use crate::tools::{self, Tool};
use crate::validate::validate_url;
use reqwest::blocking::Client;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::Instant;

/// What kind of media source a URL is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Hls,
    Dash,
    /// A web page handed to yt-dlp.
    Page,
}

impl MediaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MediaKind::Hls => "hls",
            MediaKind::Dash => "dash",
            MediaKind::Page => "page",
        }
    }
    pub fn parse(s: &str) -> Option<MediaKind> {
        match s {
            "hls" => Some(MediaKind::Hls),
            "dash" => Some(MediaKind::Dash),
            "page" => Some(MediaKind::Page),
            _ => None,
        }
    }
}

/// Detect a stream from the URL path and/or the Content-Type.
/// HTML pages are reported as `Page`; the caller decides whether yt-dlp
/// is available to handle them.
pub fn detect_kind(url: &str, content_type: Option<&str>) -> Option<MediaKind> {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    if path.ends_with(".m3u8") || ct.contains("mpegurl") {
        return Some(MediaKind::Hls);
    }
    if path.ends_with(".mpd") || ct.contains("dash+xml") {
        return Some(MediaKind::Dash);
    }
    if ct.starts_with("text/html") || ct.starts_with("application/xhtml") {
        return Some(MediaKind::Page);
    }
    None
}

/// Default file name for a stream the user did not name.
pub fn default_media_filename(url: &str, kind: MediaKind, have_ffmpeg: bool) -> String {
    let ext = match kind {
        MediaKind::Hls if !have_ffmpeg => "ts",
        _ => "mp4",
    };
    mediajobs::default_stream_name(url, ext)
}

const NO_YTDLP: &str = "This link is a web page, not a file. To download videos from pages such as YouTube, put yt-dlp.exe in the 'tools' folder next to FetchForge (or set its path in settings).";
const NEED_FFMPEG: &str = "This stream has separate video and audio tracks. Put ffmpeg.exe in the 'tools' folder next to FetchForge (or set its path in settings) so FetchForge can combine them without re-encoding.";
const MAX_TEXT: usize = 32 * 1024 * 1024;

/// AES-128 key and IV for one segment.
type KeyIv = ([u8; 16], [u8; 16]);

fn resolve(base: &str, rel: &str) -> Result<String, String> {
    let joined = url::Url::parse(base)
        .and_then(|b| b.join(rel.trim()))
        .map_err(|e| format!("Invalid media URL '{rel}': {e}"))?;
    match joined.scheme() {
        "http" | "https" => Ok(joined.to_string()),
        other => Err(format!(
            "Unsupported URL scheme '{other}' inside the stream (only http/https are allowed)."
        )),
    }
}

fn fetch_bytes(
    c: &Client,
    opts: &DownloadOptions,
    url: &str,
    range: Option<(u64, u64)>,
) -> Result<Vec<u8>, String> {
    let mut req = c.get(url);
    if let Some(r) = &opts.referer {
        req = req.header("Referer", r.clone());
    }
    if let Some((off, len)) = range {
        if len == 0 {
            return Ok(Vec::new());
        }
        req = req.header("Range", format!("bytes={}-{}", off, off + len - 1));
    }
    let resp = req.send().map_err(|e| friendly_net_error(&e))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(http_error(status));
    }
    let mut body = Vec::new();
    resp.take(4 * 1024 * 1024 * 1024)
        .read_to_end(&mut body)
        .map_err(|e| format!("Read failed: {e}"))?;
    if let Some((off, len)) = range {
        if status == 206 {
            if body.len() as u64 != len {
                return Err(format!(
                    "Server sent {} bytes for a {len}-byte range",
                    body.len()
                ));
            }
        } else {
            // Server ignored Range: cut the piece out of the full body.
            let end = off
                .checked_add(len)
                .filter(|e| *e <= body.len() as u64)
                .ok_or("Server ignored the byte range and the file is too short")?;
            body = body[off as usize..end as usize].to_vec();
        }
    }
    Ok(body)
}

fn fetch_text(c: &Client, opts: &DownloadOptions, url: &str) -> Result<String, String> {
    let body = fetch_bytes(c, opts, url, None)
        .map_err(|e| format!("Could not load the stream manifest: {e}"))?;
    if body.len() > MAX_TEXT {
        return Err("The stream manifest is too large.".to_string());
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Final path for a stream, plus the folder it lives in.
fn final_path_for(opts: &DownloadOptions, name: &str) -> Result<PathBuf, String> {
    let name = sanitize_filename(name);
    let mut dir = opts.destination_dir.clone();
    if opts.organise_by_category {
        dir = dir.join(crate::category_for_filename(&name));
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create download folder: {e}"))?;
    Ok(unique_path(&dir, &name))
}

fn with_ext(p: &Path, ext: &str) -> PathBuf {
    p.with_extension(ext)
}

fn side_path(final_path: &Path, tag: &str) -> PathBuf {
    final_path.with_file_name(format!(
        "{}.{tag}.part",
        final_path.file_name().unwrap_or_default().to_string_lossy()
    ))
}

fn ext_of(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Progress reporting across one or two tracks.
struct Reporter<'a> {
    progress: &'a (dyn Fn(Progress) + Send + Sync),
    started: Instant,
    start_bytes: Mutex<Option<u64>>,
}

impl Reporter<'_> {
    fn report(&self, bytes: u64) {
        let mut sb = self.start_bytes.lock().unwrap();
        let base = *sb.get_or_insert(bytes);
        let secs = self.started.elapsed().as_secs_f64().max(0.001);
        (self.progress)(Progress {
            downloaded: bytes,
            total: None,
            bytes_per_sec: bytes.saturating_sub(base) as f64 / secs,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn run_track(
    c: &Client,
    opts: &DownloadOptions,
    jobs: &[Job],
    part: &Path,
    offset: u64,
    reporter: &Reporter<'_>,
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<u64, String> {
    let limiter = Mutex::new(Limiter::new(opts.bandwidth_kbps));
    let fetch = |u: &str, r: Option<(u64, u64)>| -> Result<Vec<u8>, String> {
        let body = fetch_bytes(c, opts, u, r)?;
        limiter.lock().unwrap().account(body.len());
        Ok(body)
    };
    mediajobs::run_jobs(
        jobs,
        part,
        opts.max_segments.clamp(1, 16),
        opts.max_retries,
        &fetch,
        &|b| reporter.report(offset + b),
        paused,
        cancelled,
    )
}

fn key_for(
    c: &Client,
    opts: &DownloadOptions,
    base: &str,
    key: Option<&hls::Key>,
    sequence: u64,
    cache: &mut HashMap<String, [u8; 16]>,
) -> Result<Option<KeyIv>, String> {
    let Some(key) = key else {
        return Ok(None);
    };
    let uri = resolve(base, &key.uri)?;
    let k = match cache.get(&uri) {
        Some(k) => *k,
        None => {
            let body = fetch_bytes(c, opts, &uri, None)
                .map_err(|e| format!("Could not load the AES-128 key: {e}"))?;
            let k: [u8; 16] = body
                .as_slice()
                .try_into()
                .map_err(|_| format!("The AES-128 key is {} bytes, expected 16.", body.len()))?;
            cache.insert(uri, k);
            k
        }
    };
    Ok(Some((k, hls::segment_iv(key, sequence))))
}

/// Build the job list of one HLS media playlist. Returns (jobs, is_fmp4).
fn hls_jobs(
    c: &Client,
    opts: &DownloadOptions,
    media_url: &str,
    text: Option<String>,
) -> Result<(Vec<Job>, bool), String> {
    let text = match text {
        Some(t) => t,
        None => fetch_text(c, opts, media_url)?,
    };
    let pl = hls::parse_media(&text)?;
    if !pl.ended {
        return Err("This HLS stream is live (no #EXT-X-ENDLIST). Recording live streams is not supported.".to_string());
    }
    let mut cache = HashMap::new();
    let mut jobs = Vec::with_capacity(pl.segments.len() + 1);
    let mut last_map: Option<hls::InitMap> = None;
    let mut fmp4 = false;
    for seg in &pl.segments {
        if let Some(map) = &seg.map {
            if last_map.as_ref() != Some(map) {
                fmp4 = true;
                jobs.push(Job {
                    url: resolve(media_url, &map.uri)?,
                    range: map.byte_range,
                    decrypt: key_for(c, opts, media_url, map.key.as_ref(), seg.sequence, &mut cache)?,
                });
                last_map = Some(map.clone());
            }
        }
        jobs.push(Job {
            url: resolve(media_url, &seg.uri)?,
            range: seg.byte_range,
            decrypt: key_for(c, opts, media_url, seg.key.as_ref(), seg.sequence, &mut cache)?,
        });
    }
    Ok((jobs, fmp4))
}

fn cleanup(parts: &[&Path]) {
    for p in parts {
        let _ = std::fs::remove_file(p);
        mediajobs::clear_checkpoint(p);
    }
}

/// Turn downloaded track files into the final file.
fn assemble(
    video: &Path,
    audio: Option<&Path>,
    final_path: &Path,
    raw_is_ts: bool,
    ffmpeg: Option<&Path>,
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, String> {
    if let Some(a) = audio {
        let ff = ffmpeg.ok_or(NEED_FFMPEG)?;
        tools::ffmpeg_mux(ff, &[video, a], final_path, paused, cancelled)?;
        cleanup(&[video, a]);
        return Ok(final_path.to_path_buf());
    }
    let want = ext_of(final_path);
    if raw_is_ts && want != "ts" {
        if let Some(ff) = ffmpeg {
            tools::ffmpeg_mux(ff, &[video], final_path, paused, cancelled)?;
            cleanup(&[video]);
            return Ok(final_path.to_path_buf());
        }
        // No ffmpeg: keep the MPEG-TS bytes under an honest extension.
        let ts = unique_path(
            final_path.parent().unwrap_or(Path::new(".")),
            &with_ext(final_path, "ts")
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
        );
        std::fs::rename(video, &ts).map_err(|e| format!("Could not finish download: {e}"))?;
        mediajobs::clear_checkpoint(video);
        return Ok(ts);
    }
    let target = if !raw_is_ts && want == "ts" {
        // fMP4 segments are MP4 data, not MPEG-TS.
        unique_path(
            final_path.parent().unwrap_or(Path::new(".")),
            &with_ext(final_path, "mp4")
                .file_name()
                .unwrap_or_default()
                .to_string_lossy(),
        )
    } else {
        final_path.to_path_buf()
    };
    std::fs::rename(video, &target).map_err(|e| format!("Could not finish download: {e}"))?;
    mediajobs::clear_checkpoint(video);
    Ok(target)
}

fn stream_name(opts: &DownloadOptions, kind: MediaKind, have_ffmpeg: bool) -> String {
    opts.filename
        .clone()
        .filter(|f| !f.trim().is_empty())
        .unwrap_or_else(|| default_media_filename(&opts.url, kind, have_ffmpeg))
}

fn download_hls_opts(
    opts: &DownloadOptions,
    progress: &(dyn Fn(Progress) + Send + Sync),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, String> {
    let url = validate_url(&opts.url)?;
    let c = client(opts)?;
    let ffmpeg = tools::find_tool(Tool::Ffmpeg, opts.ffmpeg_path.as_deref());
    let text = fetch_text(&c, opts, &url)?;
    let (media_url, media_text, audio_url) = if hls::is_master(&text) {
        let m = hls::parse_master(&text);
        let i = hls::pick_variant(&m.variants, opts.media_max_height)
            .ok_or("Master playlist contains no variant")?;
        let v = &m.variants[i];
        let audio = match hls::pick_audio(&m, v).and_then(|a| a.uri.clone()) {
            Some(u) => Some(resolve(&url, &u)?),
            None => None,
        };
        (resolve(&url, &v.uri)?, None, audio)
    } else {
        (url.clone(), Some(text), None)
    };
    if audio_url.is_some() && ffmpeg.is_none() {
        return Err(NEED_FFMPEG.to_string());
    }
    let (video_jobs, fmp4) = hls_jobs(&c, opts, &media_url, media_text)?;
    let audio_jobs = match &audio_url {
        Some(u) => Some(hls_jobs(&c, opts, u, None)?.0),
        None => None,
    };
    let final_path = final_path_for(opts, &stream_name(opts, MediaKind::Hls, ffmpeg.is_some()))?;
    let reporter = Reporter {
        progress,
        started: Instant::now(),
        start_bytes: Mutex::new(None),
    };
    let vpart = side_path(&final_path, "video");
    let vbytes = run_track(&c, opts, &video_jobs, &vpart, 0, &reporter, paused, cancelled)?;
    let apart = side_path(&final_path, "audio");
    if let Some(aj) = &audio_jobs {
        run_track(&c, opts, aj, &apart, vbytes, &reporter, paused, cancelled)?;
    }
    assemble(
        &vpart,
        audio_jobs.as_ref().map(|_| apart.as_path()),
        &final_path,
        !fmp4,
        ffmpeg.as_deref(),
        paused,
        cancelled,
    )
}

fn dash_track_jobs(manifest_url: &str, t: &dash::Track) -> Result<Vec<Job>, String> {
    let mut base = manifest_url.to_string();
    for b in &t.bases {
        base = resolve(&base, b)?;
    }
    let mut jobs = Vec::with_capacity(t.media.len() + 1);
    if let Some(i) = &t.init {
        jobs.push(Job {
            url: resolve(&base, i)?,
            range: None,
            decrypt: None,
        });
    }
    for m in &t.media {
        jobs.push(Job {
            url: resolve(&base, m)?,
            range: None,
            decrypt: None,
        });
    }
    Ok(jobs)
}

/// A single-file track is fetched by the normal HTTP engine (segmented,
/// resumable) instead of being read into memory.
fn single_file_track(
    opts: &DownloadOptions,
    url: &str,
    part: &Path,
    progress: &(dyn Fn(Progress) + Send + Sync),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    if part.exists() {
        return Ok(());
    }
    let dir = part.parent().unwrap_or(Path::new(".")).to_path_buf();
    let name = part.file_name().unwrap_or_default().to_string_lossy().to_string();
    let track_opts = DownloadOptions {
        url: url.to_string(),
        destination_dir: dir,
        filename: Some(format!("{name}.track")),
        organise_by_category: false,
        expected_sha256: None,
        ..opts.clone()
    };
    let got = crate::download::download(&track_opts, progress, paused, cancelled)?;
    std::fs::rename(&got, part).map_err(|e| format!("Could not finish track: {e}"))
}

fn download_dash_opts(
    opts: &DownloadOptions,
    progress: &(dyn Fn(Progress) + Send + Sync),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, String> {
    let url = validate_url(&opts.url)?;
    let c = client(opts)?;
    let ffmpeg = tools::find_tool(Tool::Ffmpeg, opts.ffmpeg_path.as_deref());
    let text = fetch_text(&c, opts, &url)?;
    let tracks = dash::parse_mpd(&text)?;
    let (video, audio) = dash::pick_tracks(&tracks, opts.media_max_height);
    let (first, second) = match (video, audio) {
        (Some(v), Some(a)) => {
            if ffmpeg.is_none() {
                return Err(NEED_FFMPEG.to_string());
            }
            (v, Some(a))
        }
        (Some(v), None) => (v, None),
        (None, Some(a)) => (a, None),
        (None, None) => return Err("No audio or video track found in this DASH manifest.".to_string()),
    };
    let mut name = stream_name(opts, MediaKind::Dash, ffmpeg.is_some());
    if first.kind == TrackKind::Audio && opts.filename.is_none() {
        name = with_ext(Path::new(&name), "m4a").to_string_lossy().to_string();
    }
    let final_path = final_path_for(opts, &name)?;
    let reporter = Reporter {
        progress,
        started: Instant::now(),
        start_bytes: Mutex::new(None),
    };
    let parts = [side_path(&final_path, "video"), side_path(&final_path, "audio")];
    let mut offset = 0u64;
    for (t, part) in std::iter::once(first).chain(second).zip(parts.iter()) {
        let jobs = dash_track_jobs(&url, t)?;
        if t.init.is_none() && jobs.len() == 1 {
            let off = offset;
            let rep = |p: Progress| reporter.report(off + p.downloaded);
            single_file_track(opts, &jobs[0].url, part, &rep, paused, cancelled)?;
            offset += std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
        } else {
            offset += run_track(&c, opts, &jobs, part, offset, &reporter, paused, cancelled)?;
        }
    }
    assemble(
        &parts[0],
        second.map(|_| parts[1].as_path()),
        &final_path,
        false,
        ffmpeg.as_deref(),
        paused,
        cancelled,
    )
}

fn short_hash(s: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(s.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn download_page(
    opts: &DownloadOptions,
    progress: &(dyn Fn(Progress) + Send + Sync),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, String> {
    let url = validate_url(&opts.url)?;
    let ytdlp = tools::find_tool(Tool::YtDlp, opts.ytdlp_path.as_deref()).ok_or(NO_YTDLP)?;
    let ffmpeg = tools::find_tool(Tool::Ffmpeg, opts.ffmpeg_path.as_deref());
    let mut dir = opts.destination_dir.clone();
    if opts.organise_by_category {
        dir = dir.join("Video");
    }
    let temp_dir = dir.join(format!(".fetchforge-tmp-{}", short_hash(&url)));
    let stem = opts
        .filename
        .as_deref()
        .map(sanitize_filename)
        .map(|f| {
            Path::new(&f)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or(f.clone())
        })
        .filter(|s| !s.is_empty());
    let job = tools::YtDlpJob {
        ytdlp: &ytdlp,
        ffmpeg: ffmpeg.as_deref(),
        url: &url,
        dest_dir: &dir,
        temp_dir: &temp_dir,
        stem: stem.as_deref(),
        max_height: opts.media_max_height,
        bandwidth_kbps: opts.bandwidth_kbps,
    };
    tools::run_ytdlp(&job, progress, paused, cancelled)
}

/// Download a stream or video page. Pause / cancel use the same
/// `__PAUSED__` / `__CANCELLED__` sentinels as `download`.
pub fn download_media(
    kind: MediaKind,
    opts: &DownloadOptions,
    progress: &(dyn Fn(Progress) + Send + Sync),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, String> {
    let path = match kind {
        MediaKind::Hls => download_hls_opts(opts, progress, paused, cancelled)?,
        MediaKind::Dash => download_dash_opts(opts, progress, paused, cancelled)?,
        MediaKind::Page => download_page(opts, progress, paused, cancelled)?,
    };
    if let Some(expected) = &opts.expected_sha256 {
        crate::integrity::verify_sha256_or_quarantine(&path, expected)?;
    }
    Ok(path)
}

/// HLS download into `destination_dir/filename` (kept for API
/// compatibility; `download_media` is the full entry point).
pub fn download_hls(
    manifest_url: &str,
    destination_dir: &Path,
    filename: &str,
    referer: &Option<String>,
    progress: &(dyn Fn(Progress) + Send + Sync),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, String> {
    let opts = DownloadOptions {
        url: manifest_url.to_string(),
        destination_dir: destination_dir.to_path_buf(),
        filename: Some(filename.to_string()),
        referer: referer.clone(),
        organise_by_category: false,
        ..Default::default()
    };
    download_media(MediaKind::Hls, &opts, progress, paused, cancelled)
}

/// DASH download into `destination_dir/filename`.
pub fn download_dash(
    manifest_url: &str,
    destination_dir: &Path,
    filename: &str,
    referer: &Option<String>,
    progress: &(dyn Fn(Progress) + Send + Sync),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, String> {
    let opts = DownloadOptions {
        url: manifest_url.to_string(),
        destination_dir: destination_dir.to_path_buf(),
        filename: Some(filename.to_string()),
        referer: referer.clone(),
        organise_by_category: false,
        ..Default::default()
    };
    download_media(MediaKind::Dash, &opts, progress, paused, cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_kinds() {
        assert_eq!(detect_kind("https://a/b/master.m3u8?x=1", None), Some(MediaKind::Hls));
        assert_eq!(detect_kind("https://a/b/x", Some("application/vnd.apple.mpegurl")), Some(MediaKind::Hls));
        assert_eq!(detect_kind("https://a/b/x.MPD", None), Some(MediaKind::Dash));
        assert_eq!(detect_kind("https://youtube.com/watch?v=1", Some("text/html; charset=utf-8")), Some(MediaKind::Page));
        assert_eq!(detect_kind("https://a/b/file.zip", Some("application/zip")), None);
    }

    #[test]
    fn resolve_only_http() {
        assert_eq!(resolve("https://a.com/x/p.m3u8", "s1.ts").unwrap(), "https://a.com/x/s1.ts");
        assert!(resolve("https://a.com/x/p.m3u8", "file:///etc/passwd").is_err());
        assert!(resolve("https://a.com/x/p.m3u8", "data:text/plain,hi").is_err());
    }
}
