//! A server that answers only two connections at a time (the third and
//! later ones stall with no response). Found on a real Windows test
//! against proof.ovh.net: with 8 connections, 6 never received a byte,
//! the download hung, and pause did not take effect. Now a stalled
//! connection gives its part back after the 30 s read timeout, the
//! working connections finish everything, and the file is correct.
use fetchforge_engine::{download, DownloadOptions};
use std::process::{Child, Command};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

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

#[test]
fn stalled_connections_do_not_block_or_fail_the_download() {
    let root = std::env::temp_dir().join("fetchforge-limited-root");
    let _ = std::fs::create_dir_all(&root);
    let size = 6 * 1024 * 1024;
    let data: Vec<u8> = (0..size).map(|i| ((i * 7 + i / 13) % 253) as u8).collect();
    std::fs::write(root.join("limited-data.bin"), &data).unwrap();
    let mut server = match start_server(&root, 8776) {
        Some(c) => c,
        None => {
            eprintln!("skipping: test server unavailable");
            return;
        }
    };
    let dir = std::env::temp_dir().join("fetchforge-limited-out");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let opts = DownloadOptions {
        url: "http://127.0.0.1:8776/limited.bin".to_string(),
        destination_dir: dir.clone(),
        filename: Some("limited.bin".to_string()),
        max_segments: 6,
        max_retries: 0,
        organise_by_category: false,
        ..Default::default()
    };
    let paused = AtomicBool::new(false);
    let cancelled = AtomicBool::new(false);
    let started = Instant::now();
    let result = download(&opts, &|_| {}, &paused, &cancelled);
    let _ = server.kill();
    let path = result.expect("download must finish with only two working connections");
    assert_eq!(std::fs::read(&path).unwrap(), data);
    assert!(
        started.elapsed() < Duration::from_secs(120),
        "took {:?}",
        started.elapsed()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
