//! Post-download integrity checks (Zing's "Scanning" stage, SHA-256 part).

use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

/// SHA-256 of a file as lowercase hex, streamed in 1 MiB blocks.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("Cannot read file to hash: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("Cannot read file to hash: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Normalise a user-supplied hash: trims, lowercases, and accepts an
/// optional `sha256:` prefix. Returns None unless it is 64 hex digits.
pub fn normalise_sha256(raw: &str) -> Option<String> {
    let t = raw.trim();
    let t = t
        .strip_prefix("sha256:")
        .or_else(|| t.strip_prefix("SHA256:"))
        .unwrap_or(t)
        .trim()
        .to_ascii_lowercase();
    if t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(t)
    } else {
        None
    }
}

/// Verify `path` against `expected`. On a mismatch the file is renamed to
/// `<name>.sha256-mismatch` (never deleted, never left under its real
/// name) and an error explains what happened.
pub fn verify_sha256_or_quarantine(path: &Path, expected: &str) -> Result<String, String> {
    let want = normalise_sha256(expected).ok_or_else(|| {
        "The expected SHA-256 is not 64 hexadecimal characters, so the file could not be checked."
            .to_string()
    })?;
    let got = sha256_file(path)?;
    if got == want {
        return Ok(got);
    }
    let quarantine: PathBuf = path.with_file_name(format!(
        "{}.sha256-mismatch",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let _ = std::fs::rename(path, &quarantine);
    Err(format!(
        "SHA-256 check failed: expected {want}, got {got}. The file was kept as {} and is not marked as completed.",
        quarantine.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_and_verifies() {
        let dir = std::env::temp_dir().join(format!("ff-integrity-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("abc.txt");
        std::fs::write(&p, b"abc").unwrap();
        let h = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(sha256_file(&p).unwrap(), h);
        assert!(verify_sha256_or_quarantine(&p, &format!("SHA256:{}", h.to_uppercase())).is_ok());
        let bad = "0".repeat(64);
        assert!(verify_sha256_or_quarantine(&p, &bad).is_err());
        assert!(!p.exists());
        assert!(dir.join("abc.txt.sha256-mismatch").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalise_rejects_garbage() {
        assert!(normalise_sha256("xyz").is_none());
        assert!(normalise_sha256(&"g".repeat(64)).is_none());
        assert_eq!(normalise_sha256(&format!(" {} ", "A".repeat(64))).unwrap(), "a".repeat(64));
    }
}
