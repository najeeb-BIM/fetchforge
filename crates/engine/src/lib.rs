//! FetchForge download engine.
//!
//! Pure download logic with no UI dependency, so the same crate backs
//! the Tauri desktop app on Windows and the localhost bridge.
//! Security invariants (see docs/SECURITY.md):
//! * only `http` / `https` URLs are accepted, never `file:`, `javascript:`, etc.
//! * filenames are sanitised for Windows before any filesystem use.
//! * downloads write to `<name>.part` and are atomically renamed on success.
//! * downloaded files are never executed. The only programs ever run are
//!   a user-installed ffmpeg / yt-dlp (see tools.rs), never a download.

pub mod aes128;
pub mod category;
pub mod dash;
pub mod download;
pub mod filename;
pub mod hls;
pub mod id;
pub mod integrity;
pub mod job;
pub mod media;
pub mod mediajobs;
pub mod pairing;
pub mod segplan;
pub mod state;
pub mod token;
pub mod tools;
pub mod validate;

pub use category::category_for_filename;
pub use download::{download, probe, stop_reason, DownloadOptions, Probe, Progress, StopReason};
pub use filename::{sanitize_filename, unique_path};
pub use id::generate_download_id;
pub use integrity::{sha256_file, verify_sha256_or_quarantine};
pub use job::{finish_record, media_tools_available, options_for, plan_add, run_record};
pub use media::{detect_kind, download_dash, download_hls, download_media, MediaKind};
pub use state::{DownloadRecord, Status, Store};
pub use token::generate_secure_token;
pub use validate::validate_url;
