// Tauri shell for FetchForge. The download logic lives in fetchforge-engine;
// this file only wires Tauri commands to it. The bridge binary in
// crates/bridge shares the same engine and is the path browser extensions use.
//
// NOTE: This Tauri crate is built on Windows (see scripts/build-windows.ps1
// and .github/workflows/windows-build.yml). It is NOT compiled on the Linux
// dev VM, which has no WebView2 / Windows toolchain; see docs/TEST_REPORT.md.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use fetchforge_engine::{
    finish_record, plan_add, run_record, stop_reason, DownloadOptions, DownloadRecord, Status,
    Store,
};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

struct Job {
    paused: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

struct State {
    store: Mutex<Store>,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    download_dir: PathBuf,
    data_dir: PathBuf,
    /// F08: bridge child spawned on app launch, killed on app exit.
    /// The bridge never keeps running after the app closes.
    bridge_child: Mutex<Option<std::process::Child>>,
}

/// F08 (NOT VERIFIED on Windows): spawn the bridge in serve mode next
/// to the app executable, so browser extensions can talk to it without
/// the user running anything manually. If port 18443 is already taken,
/// the bridge exits with its clear "could not bind" error (written to
/// bridge.log in the data dir) and there is NO silent port fallback.
/// If the bridge binary is missing, direct downloads in the app still
/// work; only the extension bridge path is unavailable.
fn spawn_bridge(data_dir: &PathBuf) -> Option<std::process::Child> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.to_path_buf()));
    let mut candidates = Vec::new();
    if let Some(d) = exe_dir {
        candidates.push(d.join("fetchforge-bridge.exe"));
        candidates.push(d.join("fetchforge-bridge"));
    }
    let bridge_path = candidates.into_iter().find(|c| c.exists());
    let bridge_path = match bridge_path {
        Some(p) => p,
        None => {
            eprintln!("FetchForge: bridge binary not found next to the app. Browser extension bridge path will not work; direct downloads in the app still work.");
            return None;
        }
    };
    let log_path = data_dir.join("bridge.log");
    let log_file = std::fs::File::create(&log_path).ok();
    let mut cmd = std::process::Command::new(&bridge_path);
    cmd.arg("serve")
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--port")
        .arg("18443");
    // F08b: on Windows, start the bridge with no console window. The
    // bridge used to open a blank black console next to the app, and
    // closing it killed the bridge (and Pair with it). Windows-only;
    // other platforms are unaffected.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW (0x08000000): no console window is created.
        cmd.creation_flags(0x08000000);
    }
    // The bridge logs to bridge.log (stderr); its stdout is not used in
    // serve mode, so discard it instead of inheriting the app's.
    cmd.stdout(std::process::Stdio::null());
    if let Some(f) = log_file {
        cmd.stderr(f);
    }
    match cmd.spawn() {
        Ok(child) => Some(child),
        Err(e) => {
            eprintln!("FetchForge: could not start the bridge ({e}). Browser extension bridge path will not work; direct downloads in the app still work.");
            None
        }
    }
}

#[tauri::command]
fn bridge_status(state: tauri::State<Arc<State>>) -> String {
    let mut guard = state.bridge_child.lock().unwrap();
    match guard.as_mut() {
        None => "Bridge not found next to the app. Browser extension bridge path will not work; direct downloads in the app still work.".to_string(),
        Some(child) => match child.try_wait() {
            Ok(None) => "running".to_string(),
            Ok(Some(status)) => format!(
                "Bridge stopped (exit {status}). Port 18443 may already be in use, or the bridge failed to start. See bridge.log in the FetchForge data folder. The bridge does not fall back to another port."
            ),
            Err(e) => format!("Bridge status unknown ({e})."),
        },
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn data_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local).join("FetchForge")
    } else {
        PathBuf::from(".fetchforge")
    }
}

fn download_dir() -> PathBuf {
    if let Ok(home) = std::env::var("USERPROFILE") {
        PathBuf::from(home).join("Downloads")
    } else {
        PathBuf::from("Downloads")
    }
}

#[tauri::command]
fn list_downloads(state: tauri::State<Arc<State>>) -> Vec<DownloadRecord> {
    let mut store = state.store.lock().unwrap();
    // Pick up downloads added by the bridge (browser extension) since
    // launch; without this the list never shows them until restart.
    store.reload_from_disk();
    store.all().into_iter().cloned().collect()
}

/// Engine options for the app. Reads the optional fields the bridge
/// also uses from `settings.json` in the shared data folder, so a tool
/// path or connection count set there applies to both. Missing or
/// invalid fields fall back to defaults.
fn base_options(state: &State) -> DownloadOptions {
    let mut o = DownloadOptions {
        destination_dir: state.download_dir.clone(),
        max_segments: 8,
        max_retries: 3,
        organise_by_category: true,
        ..Default::default()
    };
    let v: serde_json::Value = std::fs::read_to_string(state.data_dir.join("settings.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(serde_json::Value::Null);
    if let Some(n) = v.get("max_segments").and_then(|x| x.as_u64()) {
        o.max_segments = (n as usize).clamp(1, 32);
    }
    if let Some(n) = v.get("bandwidth_kbps").and_then(|x| x.as_u64()) {
        o.bandwidth_kbps = Some(n);
    }
    if let Some(p) = v.get("ytdlp_path").and_then(|x| x.as_str()).filter(|p| !p.trim().is_empty()) {
        o.ytdlp_path = Some(PathBuf::from(p.trim()));
    }
    if let Some(p) = v.get("ffmpeg_path").and_then(|x| x.as_str()).filter(|p| !p.trim().is_empty()) {
        o.ffmpeg_path = Some(PathBuf::from(p.trim()));
    }
    if let Some(h) = v.get("media_max_height").and_then(|x| x.as_u64()).filter(|h| *h > 0 && *h <= 10_000) {
        o.media_max_height = Some(h as u32);
    }
    o
}

// Async so the blocking probe runs on Tauri's async runtime instead of
// the IPC thread: a slow probe used to freeze the whole UI.
#[tauri::command]
async fn add_download(
    state: tauri::State<'_, Arc<State>>,
    url: String,
    filename: Option<String>,
    sha256: Option<String>,
) -> Result<DownloadRecord, String> {
    // plan_add probes the link, routes .m3u8 / .mpd streams and video
    // pages (yt-dlp) to the media engine, and turns a dead link into a
    // Failed record with the reason (same rules as the bridge).
    let rec = plan_add(&url, filename, sha256, &base_options(&state))?;
    if rec.status == Status::Failed {
        let mut store = state.store.lock().unwrap();
        store.upsert(rec.clone());
        let _ = store.save();
        return Ok(rec);
    }
    // Same idempotent-add rule as the bridge: an already-active job for
    // the same URL + filename is returned, never duplicated (two workers
    // would share one .part path and corrupt each other).
    {
        let store = state.store.lock().unwrap();
        for existing in store.all() {
            if existing.url == rec.url
                && existing.filename == rec.filename
                && existing.destination == rec.destination
                && (existing.status == Status::Queued
                    || existing.status == Status::Downloading)
            {
                return Ok(existing.clone());
            }
        }
    }
    let id = rec.id.clone();
    {
        let mut store = state.store.lock().unwrap();
        store.upsert(rec.clone());
        let _ = store.save();
    }
    let state2 = Arc::clone(&state);
    let job = Arc::new(Job {
        paused: Arc::new(AtomicBool::new(false)),
        cancelled: Arc::new(AtomicBool::new(false)),
    });
    state
        .jobs
        .lock()
        .unwrap()
        .insert(id.clone(), Arc::clone(&job));
    std::thread::spawn(move || run_download(&state2, &id, &job));
    Ok(rec)
}

fn set_status(state: &Arc<State>, id: &str, status: Status, error: Option<String>) {
    let mut store = state.store.lock().unwrap();
    if let Some(mut r) = store.get(id).cloned() {
        r.status = status;
        r.speed_bps = 0;
        if let Some(e) = error {
            r.error = Some(e);
        }
        r.updated_unix = now_unix();
        store.upsert(r);
        let _ = store.save();
    }
}

fn run_download(state: &Arc<State>, id: &str, job: &Job) {
    let rec = match state.store.lock().unwrap().get(id) {
        Some(r) => r.clone(),
        None => return,
    };
    set_status(state, id, Status::Downloading, None);
    let base = base_options(state);
    let id2 = id.to_string();
    let state2 = Arc::clone(state);
    let last_save = Mutex::new(std::time::Instant::now());
    let progress = move |p: fetchforge_engine::Progress| {
        let mut store = state2.store.lock().unwrap();
        if let Some(mut r) = store.get(&id2).cloned() {
            r.downloaded_bytes = p.downloaded;
            r.total_bytes = p.total.or(r.total_bytes);
            r.speed_bps = p.bytes_per_sec.max(0.0) as u64;
            r.updated_unix = now_unix();
            store.upsert(r);
            // With up to 32 connections, save at most every 500 ms.
            let mut last = last_save.lock().unwrap();
            if last.elapsed() >= std::time::Duration::from_millis(500) {
                *last = std::time::Instant::now();
                let _ = store.save();
            }
        }
    };
    match run_record(&rec, &base, &progress, &job.paused, &job.cancelled) {
        Ok(final_path) => {
            let mut done = rec.clone();
            finish_record(&mut done, &final_path);
            let mut store = state.store.lock().unwrap();
            if let Some(mut r) = store.get(id).cloned() {
                r.status = done.status;
                r.destination = done.destination;
                r.filename = done.filename;
                r.total_bytes = done.total_bytes;
                r.downloaded_bytes = done.downloaded_bytes;
                r.sha256 = done.sha256;
                r.speed_bps = 0;
                r.error = None;
                r.updated_unix = now_unix();
                store.upsert(r);
                let _ = store.save();
            }
        }
        Err(e) => {
            if let Some(reason) = stop_reason(&e) {
                match reason {
                    fetchforge_engine::download::StopReason::Paused => {
                        set_status(state, id, Status::Paused, None)
                    }
                    fetchforge_engine::download::StopReason::Cancelled => {
                        set_status(state, id, Status::Cancelled, None)
                    }
                }
            } else {
                set_status(state, id, Status::Failed, Some(e));
            }
        }
    }
}

#[tauri::command]
fn pause_download(state: tauri::State<Arc<State>>, id: String) {
    if let Some(job) = state.jobs.lock().unwrap().get(&id).cloned() {
        job.paused.store(true, Ordering::Relaxed);
    }
}

#[tauri::command]
fn resume_download(state: tauri::State<Arc<State>>, id: String) {
    if let Some(job) = state.jobs.lock().unwrap().get(&id).cloned() {
        job.paused.store(false, Ordering::Relaxed);
    }
    set_status(&state, &id, Status::Queued, None);
    let state2 = Arc::clone(&state);
    let job = Arc::new(Job {
        paused: Arc::new(AtomicBool::new(false)),
        cancelled: Arc::new(AtomicBool::new(false)),
    });
    state
        .jobs
        .lock()
        .unwrap()
        .insert(id.clone(), Arc::clone(&job));
    std::thread::spawn(move || run_download(&state2, &id, &job));
}

#[tauri::command]
fn cancel_download(state: tauri::State<Arc<State>>, id: String) {
    if let Some(job) = state.jobs.lock().unwrap().get(&id).cloned() {
        job.cancelled.store(true, Ordering::Relaxed);
    }
}

/// Feat 1 (NOT VERIFIED on Windows): talk to the local bridge over
/// loopback with plain TcpStream, so no new dependency is needed.
/// The token is read from the app's own data dir, never shown in the
/// UI and never sent anywhere except 127.0.0.1:18443.
// bridge_post's data_dir is intentionally unused: callers already read
// the token from data_dir via read_bridge_token, and the port is fixed
// at 127.0.0.1:18443 (the same port spawn_bridge uses), so there is no
// port or token left to look up here. Renamed to _data_dir to silence
// the warning, not a logic bug. Callers still pass &state.data_dir.
fn bridge_post(_data_dir: &PathBuf, token: &str, path: &str) -> Result<String, String> {
    use std::net::TcpStream;
    use std::time::Duration;
    let mut stream = TcpStream::connect("127.0.0.1:18443")
        .map_err(|e| format!("Bridge not reachable ({e}). Is FetchForge running?"))?;
    // Never block forever: if the bridge accepts but never answers,
    // fail visibly instead of hanging the UI.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:18443\r\nX-FetchForge-Token: {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("Bridge request failed ({e})"))?;
    let mut raw = String::new();
    stream
        .read_to_string(&mut raw)
        .map_err(|e| format!("Bridge response failed ({e})"))?;
    let (head, body) = match raw.split_once("\r\n\r\n") {
        Some((h, b)) => (h, b),
        None => ("", raw.as_str()),
    };
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if status != 200 {
        return Err(format!(
            "Bridge returned HTTP {status}: {}",
            body.trim().chars().take(200).collect::<String>()
        ));
    }
    Ok(body.to_string())
}

fn read_bridge_token(data_dir: &PathBuf) -> Result<String, String> {
    let token = std::fs::read_to_string(data_dir.join("bridge-token.txt"))
        .map_err(|_| "Bridge token not found. Wait for the bridge to start, then try again.".to_string())?;
    let token = token.trim().to_string();
    if token.is_empty() {
        return Err("Bridge token is empty. Restart FetchForge, then try again.".to_string());
    }
    Ok(token)
}

// Async so the blocking loopback call runs off the IPC thread (see
// add_download).
#[tauri::command]
async fn pair_browser(state: tauri::State<'_, Arc<State>>) -> Result<String, String> {
    let token = read_bridge_token(&state.data_dir)?;
    let body = bridge_post(&state.data_dir, &token, "/pair/generate")?;
    let v: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("Bridge returned bad JSON ({e})"))?;
    v.get("code")
        .and_then(|c| c.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "Bridge did not return a pairing code.".to_string())
}

#[tauri::command]
async fn unpair_all_browsers(state: tauri::State<'_, Arc<State>>) -> Result<(), String> {
    let token = read_bridge_token(&state.data_dir)?;
    let _ = bridge_post(&state.data_dir, &token, "/unpair-all")?;
    Ok(())
}

fn main() {
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let mut store = Store::load(dir.join("downloads.json"));
    if let Some(w) = &store.load_warning {
        eprintln!("FetchForge WARNING: {w}");
    }
    store.recover_interrupted();
    let _ = store.save();
    let bridge_child = spawn_bridge(&dir);
    let state = Arc::new(State {
        store: Mutex::new(store),
        jobs: Mutex::new(HashMap::new()),
        download_dir: download_dir(),
        data_dir: dir,
        bridge_child: Mutex::new(bridge_child),
    });
    let state_for_exit = Arc::clone(&state);
    let app = tauri::Builder::default()
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            list_downloads,
            add_download,
            pause_download,
            resume_download,
            cancel_download,
            bridge_status,
            pair_browser,
            unpair_all_browsers
        ])
        .build(tauri::generate_context!())
        .expect("error while building FetchForge");
    // F08: kill the bridge on app exit, so it never outlives the app.
    app.run(move |_app, event| {
        if let tauri::RunEvent::Exit = event {
            if let Some(mut child) = state_for_exit.bridge_child.lock().unwrap().take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    });
}
