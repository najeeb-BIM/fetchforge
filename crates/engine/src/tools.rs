//! External media tools: ffmpeg (lossless muxing) and yt-dlp (video
//! pages such as YouTube). Both are optional; FetchForge never downloads
//! or runs them unless the user installed them. Lookup order, following
//! Zing's tools manager (MIT, github.com/dxniyvl/Zing):
//! 1. an explicit path (settings),
//! 2. `FETCHFORGE_FFMPEG` / `FETCHFORGE_YTDLP`,
//! 3. `tools\` next to the FetchForge executable,
//! 4. `bin\` in the FetchForge data folder,
//! 5. PATH.
//!
//! Safety rules for running them:
//! * only an executable whose file name is exactly `ffmpeg[.exe]` /
//!   `yt-dlp[.exe]` is accepted, so a `.bat` / `.cmd` / shell wrapper can
//!   never be configured as a tool;
//! * arguments are passed as a list (no shell), and the URL always comes
//!   after `--`, so a URL can never be read as a yt-dlp option;
//! * no console window on Windows; pause / cancel kill the whole process
//!   tree (yt-dlp starts ffmpeg as a child).

use crate::download::Progress;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Ffmpeg,
    YtDlp,
}

impl Tool {
    fn stem(self) -> &'static str {
        match self {
            Tool::Ffmpeg => "ffmpeg",
            Tool::YtDlp => "yt-dlp",
        }
    }
    fn env_var(self) -> &'static str {
        match self {
            Tool::Ffmpeg => "FETCHFORGE_FFMPEG",
            Tool::YtDlp => "FETCHFORGE_YTDLP",
        }
    }
}

fn exe_name(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    }
}

/// True if `path` is a regular file named exactly like the tool.
pub fn is_acceptable_tool(tool: Tool, path: &Path) -> bool {
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()) else {
        return false;
    };
    let ok_name = name == tool.stem() || name == format!("{}.exe", tool.stem());
    ok_name && path.is_file()
}

fn data_bin_dir() -> Option<PathBuf> {
    if let Ok(d) = std::env::var("FETCHFORGE_DATA_DIR") {
        return Some(PathBuf::from(d).join("bin"));
    }
    if cfg!(windows) {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return Some(PathBuf::from(local).join("FetchForge").join("bin"));
        }
    }
    std::env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".local/share/fetchforge/bin"))
}

/// Find a tool. `explicit` wins when it is acceptable; an explicit path
/// that is not acceptable is ignored (with a log line), never executed.
pub fn find_tool(tool: Tool, explicit: Option<&Path>) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = explicit {
        if is_acceptable_tool(tool, p) {
            return Some(p.to_path_buf());
        }
        eprintln!(
            "FetchForge: ignoring the configured {} path {} (it must be an existing file named {}).",
            tool.stem(),
            p.display(),
            exe_name(tool.stem())
        );
    }
    if let Ok(p) = std::env::var(tool.env_var()) {
        candidates.push(PathBuf::from(p));
    }
    let name = exe_name(tool.stem());
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        candidates.push(dir.join("tools").join(&name));
        candidates.push(dir.join(&name));
    }
    if let Some(dir) = data_bin_dir() {
        candidates.push(dir.join(&name));
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            candidates.push(dir.join(&name));
        }
    }
    candidates.into_iter().find(|c| is_acceptable_tool(tool, c))
}

fn hidden_command(program: &Path) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

/// Kill a child and, on Windows, its children (ffmpeg under yt-dlp).
pub fn kill_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        let _ = hidden_command(Path::new("taskkill"))
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Wait for a child while honouring pause / cancel. Returns Ok(true) if
/// it exited successfully, Ok(false) on failure, Err(sentinel) if stopped.
fn supervise(child: &mut Child, paused: &AtomicBool, cancelled: &AtomicBool) -> Result<bool, String> {
    loop {
        if cancelled.load(Ordering::Relaxed) {
            kill_tree(child);
            return Err("__CANCELLED__".to_string());
        }
        if paused.load(Ordering::Relaxed) {
            kill_tree(child);
            return Err("__PAUSED__".to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) => std::thread::sleep(Duration::from_millis(150)),
            Err(e) => return Err(format!("Could not watch the media tool: {e}")),
        }
    }
}

fn container_for(path: &Path) -> &'static str {
    match path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .as_deref()
    {
        Some("mkv") => "matroska",
        Some("webm") => "webm",
        Some("m4a") => "ipod",
        Some("ts") => "mpegts",
        _ => "mp4",
    }
}

/// Lossless `ffmpeg -c copy` of one input (remux) or video + audio (mux)
/// into `output`. Writes to `<output>.muxing` first and renames, so a
/// half-written file never carries the final name.
pub fn ffmpeg_mux(
    ffmpeg: &Path,
    inputs: &[&Path],
    output: &Path,
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    if inputs.is_empty() || inputs.len() > 2 {
        return Err("ffmpeg mux needs one or two inputs".to_string());
    }
    let tmp = output.with_file_name(format!(
        "{}.muxing",
        output.file_name().unwrap_or_default().to_string_lossy()
    ));
    let _ = std::fs::remove_file(&tmp);
    let mut cmd = hidden_command(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
    for i in inputs {
        cmd.arg("-i").arg(i);
    }
    if inputs.len() == 2 {
        cmd.args(["-map", "0:v:0", "-map", "1:a:0"]);
    } else {
        cmd.args(["-map", "0"]);
    }
    cmd.args(["-c", "copy", "-f", container_for(output)])
        .arg(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not start ffmpeg: {e}"))?;
    let stderr = child.stderr.take();
    let err_lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let collector = {
        let err_lines = Arc::clone(&err_lines);
        std::thread::spawn(move || {
            if let Some(s) = stderr {
                for line in BufReader::new(s).lines().map_while(Result::ok) {
                    let mut v = err_lines.lock().unwrap();
                    v.push(line);
                    if v.len() > 20 {
                        v.remove(0);
                    }
                }
            }
        })
    };
    let result = supervise(&mut child, paused, cancelled);
    if result.is_ok() {
        let _ = collector.join();
    }
    match result {
        Ok(true) => std::fs::rename(&tmp, output)
            .map_err(|e| format!("Could not finish the muxed file: {e}")),
        Ok(false) => {
            let _ = std::fs::remove_file(&tmp);
            let detail = err_lines.lock().unwrap().join(" | ");
            Err(format!("ffmpeg could not combine the media streams: {detail}"))
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// One parsed yt-dlp output line.
#[derive(Debug, Clone, PartialEq)]
pub enum YtLine {
    Progress {
        downloaded: u64,
        total: Option<u64>,
        speed: f64,
    },
    Done(PathBuf),
    Other,
}

fn num(s: &str) -> Option<f64> {
    let v: f64 = s.trim().parse().ok()?;
    (v.is_finite() && v >= 0.0).then_some(v)
}

/// Parse the lines produced by our `--progress-template` / `--print`.
pub fn parse_ytdlp_line(line: &str) -> YtLine {
    if let Some(rest) = line.strip_prefix("FFDONE ") {
        let p = rest.trim();
        if !p.is_empty() {
            return YtLine::Done(PathBuf::from(p));
        }
    }
    if let Some(rest) = line.strip_prefix("FFPROG ") {
        let f: Vec<&str> = rest.split_whitespace().collect();
        if f.len() == 4 {
            if let Some(d) = num(f[0]) {
                return YtLine::Progress {
                    downloaded: d as u64,
                    total: num(f[1]).or_else(|| num(f[2])).map(|t| t as u64),
                    speed: num(f[3]).unwrap_or(0.0),
                };
            }
        }
    }
    YtLine::Other
}

/// yt-dlp format selector, optionally capped at a height.
pub fn ytdlp_format(max_height: Option<u32>, have_ffmpeg: bool) -> String {
    match (max_height, have_ffmpeg) {
        (Some(h), true) => format!("bv*[height<={h}]+ba/b[height<={h}]/bv*+ba/b"),
        (None, true) => "bv*+ba/b".to_string(),
        // Without ffmpeg yt-dlp cannot merge: pick a single-file format.
        (Some(h), false) => format!("b[height<={h}]/b"),
        (None, false) => "b".to_string(),
    }
}

pub struct YtDlpJob<'a> {
    pub ytdlp: &'a Path,
    pub ffmpeg: Option<&'a Path>,
    pub url: &'a str,
    pub dest_dir: &'a Path,
    /// Stable per download, so a paused job resumes its own `.part` files.
    pub temp_dir: &'a Path,
    /// Output name without extension; None = "<title> [<id>]".
    pub stem: Option<&'a str>,
    pub max_height: Option<u32>,
    pub bandwidth_kbps: Option<u64>,
}

/// Run yt-dlp for one video page and return the finished file's path.
pub fn run_ytdlp(
    job: &YtDlpJob<'_>,
    progress: &dyn Fn(Progress),
    paused: &AtomicBool,
    cancelled: &AtomicBool,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(job.dest_dir).map_err(|e| format!("Cannot create download folder: {e}"))?;
    std::fs::create_dir_all(job.temp_dir).map_err(|e| format!("Cannot create temp folder: {e}"))?;
    let template = match job.stem {
        Some(s) => format!("{}.%(ext)s", s.replace('%', "%%")),
        None => "%(title).150B [%(id)s].%(ext)s".to_string(),
    };
    let mut cmd = hidden_command(job.ytdlp);
    cmd.args([
        "--ignore-config",
        "--no-playlist",
        "--newline",
        "--no-colors",
        "--no-mtime",
        "--windows-filenames",
        "--progress",
        "--progress-template",
        "download:FFPROG %(progress.downloaded_bytes)s %(progress.total_bytes)s %(progress.total_bytes_estimate)s %(progress.speed)s",
        "--print",
        "after_move:FFDONE %(filepath)s",
        "-f",
    ])
    .arg(ytdlp_format(job.max_height, job.ffmpeg.is_some()));
    if let Some(ff) = job.ffmpeg {
        cmd.arg("--ffmpeg-location").arg(ff);
        cmd.args(["--merge-output-format", "mp4"]);
    }
    if let Some(k) = job.bandwidth_kbps.filter(|k| *k > 0) {
        cmd.arg("--limit-rate").arg((k * 1024 / 8).to_string());
    }
    cmd.arg("-P")
        .arg(format!("home:{}", job.dest_dir.display()))
        .arg("-P")
        .arg(format!("temp:{}", job.temp_dir.display()))
        .arg("-o")
        .arg(template)
        .arg("--")
        .arg(job.url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not start yt-dlp: {e}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let last_error = Arc::new(Mutex::new(String::new()));
    let err_thread = {
        let last_error = Arc::clone(&last_error);
        std::thread::spawn(move || {
            if let Some(s) = stderr {
                for line in BufReader::new(s).lines().map_while(Result::ok) {
                    if line.starts_with("ERROR") {
                        *last_error.lock().unwrap() = line;
                    }
                }
            }
        })
    };
    let lines: Arc<Mutex<Vec<YtLine>>> = Arc::new(Mutex::new(Vec::new()));
    let out_thread = {
        let lines = Arc::clone(&lines);
        std::thread::spawn(move || {
            if let Some(s) = stdout {
                for line in BufReader::new(s).lines().map_while(Result::ok) {
                    let parsed = parse_ytdlp_line(&line);
                    if parsed != YtLine::Other {
                        lines.lock().unwrap().push(parsed);
                    }
                }
            }
        })
    };
    let mut final_path: Option<PathBuf> = None;
    let drain = |final_path: &mut Option<PathBuf>| {
        for l in lines.lock().unwrap().drain(..) {
            match l {
                YtLine::Progress {
                    downloaded,
                    total,
                    speed,
                } => progress(Progress {
                    downloaded,
                    total,
                    bytes_per_sec: speed,
                }),
                YtLine::Done(p) => *final_path = Some(p),
                YtLine::Other => {}
            }
        }
    };
    let status = loop {
        drain(&mut final_path);
        if cancelled.load(Ordering::Relaxed) {
            kill_tree(&mut child);
            break Err("__CANCELLED__".to_string());
        }
        if paused.load(Ordering::Relaxed) {
            kill_tree(&mut child);
            break Err("__PAUSED__".to_string());
        }
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s.success()),
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => break Err(format!("Could not watch yt-dlp: {e}")),
        }
    };
    if status.is_ok() {
        // Exited by itself: read the last lines. After a pause / cancel
        // kill the reader threads are left to finish on their own, so a
        // stray grandchild holding the pipe can never block the stop.
        let _ = out_thread.join();
        let _ = err_thread.join();
    }
    drain(&mut final_path);
    match status {
        Ok(true) => {
            let _ = std::fs::remove_dir_all(job.temp_dir);
            match final_path {
                Some(p) if p.is_file() => Ok(p),
                _ => Err("yt-dlp finished but did not report the saved file.".to_string()),
            }
        }
        Ok(false) => {
            let e = last_error.lock().unwrap().clone();
            Err(if e.is_empty() {
                "yt-dlp could not download this page.".to_string()
            } else {
                format!("yt-dlp: {}", e.trim_start_matches("ERROR:").trim())
            })
        }
        Err(e) => {
            if e == "__CANCELLED__" {
                let _ = std::fs::remove_dir_all(job.temp_dir);
            }
            Err(e)
        }
    }
}

/// `yt-dlp --version` / `ffmpeg -version` first line, for diagnostics.
pub fn tool_version(tool: Tool, path: &Path) -> Option<String> {
    let flag = match tool {
        Tool::Ffmpeg => "-version",
        Tool::YtDlp => "--version",
    };
    let out = hidden_command(path)
        .arg(flag)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|l| l.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_progress_and_done_lines() {
        assert_eq!(
            parse_ytdlp_line("FFPROG 1024 NA 4096 512.5"),
            YtLine::Progress {
                downloaded: 1024,
                total: Some(4096),
                speed: 512.5
            }
        );
        assert_eq!(
            parse_ytdlp_line("FFPROG 10 20 NA NA"),
            YtLine::Progress {
                downloaded: 10,
                total: Some(20),
                speed: 0.0
            }
        );
        assert_eq!(parse_ytdlp_line("FFPROG NA NA NA NA"), YtLine::Other);
        assert_eq!(
            parse_ytdlp_line("FFDONE C:\\Users\\a\\Downloads\\x [id].mp4"),
            YtLine::Done(PathBuf::from("C:\\Users\\a\\Downloads\\x [id].mp4"))
        );
        assert_eq!(parse_ytdlp_line("[youtube] abc: Downloading"), YtLine::Other);
    }

    #[test]
    fn rejects_wrappers_and_wrong_names() {
        let dir = std::env::temp_dir().join(format!("ff-tools-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let bat = dir.join("yt-dlp.bat");
        let good = dir.join(exe_name("yt-dlp"));
        let other = dir.join(exe_name("evil"));
        for p in [&bat, &good, &other] {
            std::fs::write(p, b"x").unwrap();
        }
        assert!(!is_acceptable_tool(Tool::YtDlp, &bat));
        assert!(!is_acceptable_tool(Tool::YtDlp, &other));
        assert!(is_acceptable_tool(Tool::YtDlp, &good));
        assert!(!is_acceptable_tool(Tool::Ffmpeg, &good));
        assert!(!is_acceptable_tool(Tool::YtDlp, &dir));
        assert_eq!(find_tool(Tool::YtDlp, Some(&good)), Some(good.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_selector() {
        assert_eq!(ytdlp_format(None, true), "bv*+ba/b");
        assert!(ytdlp_format(Some(720), true).contains("height<=720"));
        assert_eq!(ytdlp_format(None, false), "b");
    }
}
