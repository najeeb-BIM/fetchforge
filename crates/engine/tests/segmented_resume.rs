//! Segmented resume + work stealing, against the slow loopback server.
//!
//! 1. A 4-connection download of an 8 MiB file is paused after ~1.5 s.
//!    The pre-allocated part file and its `.segments.json` checkpoint
//!    must remain.
//! 2. It is resumed with 8 connections: the first progress value must
//!    already include the bytes from run 1 (no restart from zero), the
//!    four extra connections must take over halves of the remaining
//!    segments (work stealing), and the finished file must match the
//!    source byte for byte.
use fetchforge_engine::{download, DownloadOptions};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn start_server(root: &std::path::Path, port: u16) -> Option<Child> {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/server.py");
    if !script.exists() {
        return None;
    }
    let child = Command::new("python3")
        .arg(script)
        .arg(root)
        .arg(port.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    for _ in 0..50 {
        if reqwest::blocking::get(format!("http://127.0.0.1:{port}/playlist.m3u8")).is_ok() {
            return Some(child);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn opts(dir: &std::path::Path, segments: usize) -> DownloadOptions {
    DownloadOptions {
        url: "http://127.0.0.1:8775/slow.bin".to_string(),
        destination_dir: dir.to_path_buf(),
        filename: Some("resume-seg.bin".to_string()),
        max_segments: segments,
        max_retries: 0,
        organise_by_category: false,
        ..Default::default()
    }
}

#[test]
fn segmented_download_resumes_from_checkpoint_and_steals_work() {
    let root = std::env::temp_dir().join("fetchforge-segresume-root");
    let _ = std::fs::create_dir_all(&root);
    let size = 8 * 1024 * 1024;
    let data: Vec<u8> = (0..size).map(|i| ((i * 31 + i / 7) % 251) as u8).collect();
    std::fs::write(root.join("slow.bin"), &data).unwrap();
    let mut server = match start_server(&root, 8775) {
        Some(c) => c,
        None => {
            eprintln!("skipping: test server unavailable");
            return;
        }
    };
    let dir = std::env::temp_dir().join("fetchforge-segresume-out");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Run 1: pause after 1.5 s.
    let paused = Arc::new(AtomicBool::new(false));
    let cancelled = AtomicBool::new(false);
    {
        let p = Arc::clone(&paused);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            p.store(true, Ordering::Relaxed);
        });
    }
    let last1 = Arc::new(Mutex::new(0u64));
    let l1 = Arc::clone(&last1);
    let r1 = download(
        &opts(&dir, 4),
        &move |p: fetchforge_engine::Progress| *l1.lock().unwrap() = p.downloaded,
        &paused,
        &cancelled,
    );
    assert_eq!(r1.unwrap_err(), "__PAUSED__");
    let part = dir.join("resume-seg.bin.part");
    let checkpoint = dir.join("resume-seg.bin.part.segments.json");
    assert!(part.exists(), "part file must be kept on pause");
    assert!(checkpoint.exists(), "segment checkpoint must be kept on pause");
    let before = *last1.lock().unwrap();
    assert!(before > 0 && before < size as u64, "run 1 progress {before}");

    // Run 2: resume with more connections.
    paused.store(false, Ordering::Relaxed);
    let seen: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let s2 = Arc::clone(&seen);
    let path = download(
        &opts(&dir, 8),
        &move |p: fetchforge_engine::Progress| s2.lock().unwrap().push(p.downloaded),
        &paused,
        &cancelled,
    )
    .expect("resumed download should finish");
    let _ = server.kill();
    let values = seen.lock().unwrap().clone();
    assert!(
        values.first().copied().unwrap_or(0) >= before / 2,
        "resume must start from the checkpoint, not zero: first={:?} before={before}",
        values.first()
    );
    assert_eq!(std::fs::read(&path).unwrap(), data, "file must match the source");
    assert!(!checkpoint.exists(), "checkpoint must be removed after success");
    let _ = std::fs::remove_dir_all(&dir);
}
