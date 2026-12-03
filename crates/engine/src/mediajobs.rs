//! Segment job runner for HLS / DASH (std only; the network fetch is
//! passed in, so this file is unit-tested without a server).
//!
//! Following Zing's media downloader (MIT, github.com/dxniyvl/Zing):
//! segments are fetched by several connections at once, written strictly
//! in playlist order, decrypted when the playlist uses clear AES-128, and
//! the position is checkpointed after every batch, so a paused or
//! crashed stream resumes at the next segment instead of starting over.

use crate::aes128::decrypt_aes_128_cbc_pkcs7;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// One piece of output: an init section or a media segment.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub url: String,
    /// (offset, length) inside `url`, for byte-range playlists.
    pub range: Option<(u64, u64)>,
    /// (key, iv) for AES-128-CBC.
    pub decrypt: Option<([u8; 16], [u8; 16])>,
}

/// Fetch `url` (optionally a byte range) and return its body.
pub type Fetch<'a> = dyn Fn(&str, Option<(u64, u64)>) -> Result<Vec<u8>, String> + Sync + 'a;

fn checkpoint_path(part: &Path) -> PathBuf {
    part.with_file_name(format!(
        "{}.media-resume",
        part.file_name().unwrap_or_default().to_string_lossy()
    ))
}

/// Remove the resume checkpoint of `part` (after success or cancel).
pub fn clear_checkpoint(part: &Path) {
    let _ = std::fs::remove_file(checkpoint_path(part));
}

/// Signature of a job list: the same playlist produces the same jobs, so
/// a checkpoint is only reused for exactly the same stream.
pub fn signature(jobs: &[Job]) -> String {
    // FNV-1a over urls and ranges; collisions only cost a fresh restart.
    let mut h: u64 = 0xcbf29ce484222325;
    for j in jobs {
        for b in j.url.bytes().chain(format!("{:?}", j.range).bytes()) {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    format!("{}:{h:016x}", jobs.len())
}

fn load_checkpoint(part: &Path, sig: &str) -> Option<(usize, u64)> {
    let text = std::fs::read_to_string(checkpoint_path(part)).ok()?;
    let mut l = text.lines();
    if l.next()? != sig {
        return None;
    }
    let next: usize = l.next()?.parse().ok()?;
    let bytes: u64 = l.next()?.parse().ok()?;
    let len = std::fs::metadata(part).ok()?.len();
    (len >= bytes).then_some((next, bytes))
}

fn save_checkpoint(part: &Path, sig: &str, next: usize, bytes: u64) {
    let path = checkpoint_path(part);
    let tmp = path.with_extension("tmp");
    if std::fs::symlink_metadata(&tmp).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        let _ = std::fs::remove_file(&tmp);
    }
    if std::fs::write(&tmp, format!("{sig}\n{next}\n{bytes}\n")).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn fetch_one(job: &Job, fetch: &Fetch<'_>, retries: u32) -> Result<Vec<u8>, String> {
    let mut last = String::new();
    for attempt in 0..=retries {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(500 << attempt.min(4)));
        }
        match fetch(&job.url, job.range) {
            Ok(body) => {
                return match &job.decrypt {
                    Some((key, iv)) => decrypt_aes_128_cbc_pkcs7(&body, key, iv),
                    None => Ok(body),
                }
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Download `jobs` into `part`, in order, `parallel` at a time.
/// `progress` receives the total bytes written so far.
/// Returns the final byte count, or `__PAUSED__` / `__CANCELLED__`.
#[allow(clippy::too_many_arguments)]
pub fn run_jobs(
    jobs: &[Job],
    part: &Path,
    parallel: usize,
    retries: u32,
    fetch: &Fetch<'_>,
    progress: &dyn Fn(u64),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<u64, String> {
    if jobs.is_empty() {
        return Err("The stream contains no media segments.".to_string());
    }
    if std::fs::symlink_metadata(part).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        let _ = std::fs::remove_file(part);
    }
    let sig = signature(jobs);
    let (mut next, mut written) = load_checkpoint(part, &sig).unwrap_or((0, 0));
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(part)
        .map_err(|e| format!("Cannot write download file: {e}"))?;
    // Drop anything written after the last checkpoint (half a batch).
    file.set_len(written).map_err(|e| e.to_string())?;
    file.seek(SeekFrom::Start(written)).map_err(|e| e.to_string())?;
    if next > 0 {
        eprintln!("FetchForge: resuming stream at segment {next} of {}.", jobs.len());
    }
    progress(written);
    let parallel = parallel.clamp(1, 16);
    while next < jobs.len() {
        if cancelled.load(Ordering::Relaxed) {
            drop(file);
            let _ = std::fs::remove_file(part);
            clear_checkpoint(part);
            return Err("__CANCELLED__".to_string());
        }
        if paused.load(Ordering::Relaxed) {
            save_checkpoint(part, &sig, next, written);
            return Err("__PAUSED__".to_string());
        }
        let batch = &jobs[next..(next + parallel).min(jobs.len())];
        let results: Vec<Result<Vec<u8>, String>> = std::thread::scope(|s| {
            let handles: Vec<_> = batch
                .iter()
                .map(|j| s.spawn(move || fetch_one(j, fetch, retries)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| Err("segment thread failed".to_string())))
                .collect()
        });
        for r in results {
            let body = match r {
                Ok(b) => b,
                Err(e) => {
                    // Keep everything before this segment for a later resume.
                    save_checkpoint(part, &sig, next, written);
                    return Err(format!("Segment {} of {} failed: {e}", next + 1, jobs.len()));
                }
            };
            file.write_all(&body)
                .map_err(|e| format!("Write failed: {e}"))?;
            written += body.len() as u64;
            next += 1;
        }
        file.flush().map_err(|e| e.to_string())?;
        save_checkpoint(part, &sig, next, written);
        progress(written);
    }
    Ok(written)
}

/// File name for a stream when the user gave none: the last useful URL
/// path segment (`master`, `index`, `playlist`, `manifest` are skipped in
/// favour of the folder or host name) plus `ext`.
pub fn default_stream_name(url: &str, ext: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let after_scheme = no_query.split_once("://").map(|(_, r)| r).unwrap_or(no_query);
    let mut parts: Vec<&str> = after_scheme.split('/').filter(|p| !p.is_empty()).collect();
    let host = if parts.is_empty() { "video" } else { parts.remove(0) };
    let generic = ["master", "index", "playlist", "manifest", "main", "video", "stream", "chunklist"];
    let stem = parts
        .iter()
        .rev()
        .map(|p| p.rsplit_once('.').map(|(s, _)| s).unwrap_or(p))
        .find(|s| !s.is_empty() && !generic.contains(&s.to_ascii_lowercase().as_str()))
        .unwrap_or(host);
    let stem: String = stem
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' })
        .take(120)
        .collect();
    format!("{stem}.{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ff-mj-{}-{name}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d.join("out.part")
    }

    fn jobs(n: usize) -> Vec<Job> {
        (0..n)
            .map(|i| Job {
                url: format!("seg{i}"),
                range: None,
                decrypt: None,
            })
            .collect()
    }

    #[test]
    fn writes_in_order_with_parallel_batches() {
        let part = tmp("order");
        let _ = std::fs::remove_file(&part);
        clear_checkpoint(&part);
        let fetch = |u: &str, _r: Option<(u64, u64)>| -> Result<Vec<u8>, String> {
            // Later segments answer faster, order must still hold.
            let i: u64 = u[3..].parse().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20 - i));
            Ok(format!("<{u}>").into_bytes())
        };
        let p = AtomicBool::new(false);
        let c = AtomicBool::new(false);
        let n = run_jobs(&jobs(10), &part, 4, 0, &fetch, &|_| {}, &p, &c).unwrap();
        let s = std::fs::read_to_string(&part).unwrap();
        assert_eq!(s, (0..10).map(|i| format!("<seg{i}>")).collect::<String>());
        assert_eq!(n, s.len() as u64);
    }

    #[test]
    fn resumes_after_failure_without_refetching() {
        let part = tmp("resume");
        let _ = std::fs::remove_file(&part);
        clear_checkpoint(&part);
        let calls = AtomicUsize::new(0);
        let fail_at_5 = |u: &str, _r: Option<(u64, u64)>| -> Result<Vec<u8>, String> {
            calls.fetch_add(1, Ordering::SeqCst);
            if u == "seg5" {
                Err("boom".into())
            } else {
                Ok(u.as_bytes().to_vec())
            }
        };
        let p = AtomicBool::new(false);
        let c = AtomicBool::new(false);
        let e = run_jobs(&jobs(8), &part, 2, 0, &fail_at_5, &|_| {}, &p, &c).unwrap_err();
        assert!(e.contains("Segment 6 of 8"), "{e}");
        let fetched = std::sync::Mutex::new(Vec::new());
        let ok = |u: &str, _r: Option<(u64, u64)>| -> Result<Vec<u8>, String> {
            fetched.lock().unwrap().push(u.to_string());
            Ok(u.as_bytes().to_vec())
        };
        run_jobs(&jobs(8), &part, 2, 0, &ok, &|_| {}, &p, &c).unwrap();
        let s = std::fs::read_to_string(&part).unwrap();
        assert_eq!(s, "seg0seg1seg2seg3seg4seg5seg6seg7");
        let f = fetched.lock().unwrap();
        assert!(!f.contains(&"seg0".to_string()), "already-written segments must not be fetched again: {f:?}");
    }

    #[test]
    fn pause_keeps_checkpoint_and_cancel_removes_everything() {
        let part = tmp("pause");
        let _ = std::fs::remove_file(&part);
        clear_checkpoint(&part);
        let p = AtomicBool::new(true);
        let c = AtomicBool::new(false);
        let fetch = |u: &str, _r: Option<(u64, u64)>| -> Result<Vec<u8>, String> { Ok(u.as_bytes().to_vec()) };
        assert_eq!(run_jobs(&jobs(3), &part, 2, 0, &fetch, &|_| {}, &p, &c).unwrap_err(), "__PAUSED__");
        assert!(checkpoint_path(&part).exists());
        let p = AtomicBool::new(false);
        let c = AtomicBool::new(true);
        assert_eq!(run_jobs(&jobs(3), &part, 2, 0, &fetch, &|_| {}, &p, &c).unwrap_err(), "__CANCELLED__");
        assert!(!part.exists() && !checkpoint_path(&part).exists());
    }

    #[test]
    fn different_playlist_does_not_reuse_checkpoint() {
        let part = tmp("sig");
        let _ = std::fs::remove_file(&part);
        std::fs::write(&part, b"OLDDATA").unwrap();
        save_checkpoint(&part, "other", 1, 7);
        let fetch = |u: &str, _r: Option<(u64, u64)>| -> Result<Vec<u8>, String> { Ok(u.as_bytes().to_vec()) };
        let p = AtomicBool::new(false);
        let c = AtomicBool::new(false);
        run_jobs(&jobs(2), &part, 2, 0, &fetch, &|_| {}, &p, &c).unwrap();
        assert_eq!(std::fs::read_to_string(&part).unwrap(), "seg0seg1");
    }

    #[test]
    fn names() {
        assert_eq!(default_stream_name("https://cdn.x.com/show/ep1/master.m3u8?tok=1", "mp4"), "ep1.mp4");
        assert_eq!(default_stream_name("https://cdn.x.com/index.m3u8", "ts"), "cdn.x.com.ts");
        assert_eq!(default_stream_name("https://a.b/My Clip.mpd", "mp4"), "My_Clip.mp4");
    }
}
