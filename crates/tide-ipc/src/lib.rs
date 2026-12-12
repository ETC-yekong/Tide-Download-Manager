//! `tide-ipc` — the contract between every Tide process.
//!
//! Four processes make up a Tide install:
//!
//! | process     | role                                                        |
//! |-------------|-------------------------------------------------------------|
//! | `tided`     | long-lived daemon; owns the engine, the queue and the files |
//! | `tide`      | CLI client (human and `--json` output)                      |
//! | `tide-host` | browser native-messaging host spawned by Chrome/Firefox      |
//! | `tide-gui`  | optional Wayland-native window/tray                         |
//!
//! All of them speak the same newline-delimited JSON protocol over a local
//! socket (Unix domain socket, or a named pipe on Windows). Browser extensions
//! can only reach `tide-host` through the native-messaging framing, which is
//! re-encoded here as well.
//!
//! Two invariants keep the design small and robust:
//!
//! * The daemon is the only writer of download state. Clients are stateless and
//!   may connect/disconnect at any time.
//! * Frames are one JSON object per line, so the protocol is debuggable with
//!   `socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/tide/tide.sock` and version skew is
//!   handled by tolerant deserialisation rather than a handshake.
//!
//! See `docs/IPC.md` for the full method table.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

pub mod client;
pub mod endpoint;
pub mod native;
pub mod paths;
pub mod spawn;

pub use client::Client;
pub use endpoint::{BoxStream, Endpoint, Listener};

/// Bumped whenever the JSON shape changes incompatibly. Clients tolerate
/// unknown fields and unknown methods, so minor additions do not bump this.
pub const PROTOCOL_VERSION: u32 = 1;

/// Native-messaging host name. Must match the manifests written by
/// `tide-host install` and the `connectNative()` call in the extension.
pub const HOST_NAME: &str = "com.tide.dm";

/// Hard cap on a single JSON line. Prevents a runaway peer from exhausting RAM.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Method names. Kept as constants so a typo is a compile error at both ends.
pub mod methods {
    pub const PING: &str = "ping";
    pub const ADD: &str = "add";
    pub const LIST: &str = "list";
    pub const GET: &str = "get";
    pub const PAUSE: &str = "pause";
    pub const RESUME: &str = "resume";
    pub const REMOVE: &str = "remove";
    pub const RETRY: &str = "retry";
    pub const CANCEL: &str = "cancel";
    pub const PAUSE_ALL: &str = "pause_all";
    pub const RESUME_ALL: &str = "resume_all";
    pub const SETTINGS_GET: &str = "settings_get";
    pub const SETTINGS_SET: &str = "settings_set";
    pub const STATS: &str = "stats";
    pub const SUBSCRIBE: &str = "subscribe";
    pub const SHUTDOWN: &str = "shutdown";
}

/// A request line: `{"id":7,"method":"add","params":{...}}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

impl Request {
    pub fn new(id: u64, method: impl Into<String>, params: serde_json::Value) -> Self {
        Self {
            id,
            method: method.into(),
            params,
        }
    }
}

/// A response line: `{"id":7,"ok":true,"result":{...}}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiError>,
}

impl Response {
    pub fn ok(id: u64, result: serde_json::Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: u64, error: ApiError) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(error),
        }
    }
}

/// Machine-readable failure. `code` is stable; `message` is for humans.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}

impl ApiError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new("invalid_params", message)
    }

    pub fn not_found(id: &str) -> Self {
        Self::new("not_found", format!("no job with id {id}"))
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", message)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ApiError {}

/// Anything the daemon can push over a subscribed connection.
///
/// A line with an `event` key is a push; a line with `id`/`ok` is a response.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServerMessage {
    Response(Response),
    Event(Event),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// Sent once, immediately after a client subscribes.
    Hello {
        version: String,
        pid: u32,
        protocol: u32,
    },
    /// Full snapshot of one job. Sent on any change and on progress ticks.
    Job { job: JobView },
    Removed { id: String },
    /// Aggregate figures for a status bar.
    Stats {
        speed_bps: u64,
        active_jobs: u32,
        downloaded_bytes: u64,
    },
    /// Human-facing one-liner (notifications, tray tooltips).
    Notice { level: String, message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    /// Accepted, waiting for a concurrency slot.
    Queued,
    /// Probing the URL (HEAD / Range: 0-0).
    Connecting,
    Downloading,
    Paused,
    Completed,
    Failed,
    /// Stopped by the user without keeping resumable progress.
    Cancelled,
}

impl JobStatus {
    /// True while the job holds a slot and may produce bytes.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            JobStatus::Queued | JobStatus::Connecting | JobStatus::Downloading
        )
    }

    pub fn is_finished(self) -> bool {
        matches!(
            self,
            JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Connecting => "connecting",
            JobStatus::Downloading => "downloading",
            JobStatus::Paused => "paused",
            JobStatus::Completed => "completed",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        }
    }
}

impl std::fmt::Display for JobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A snapshot of one job. Cheap to clone; sent on every progress tick.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobView {
    pub id: String,
    pub url: String,
    pub filename: String,
    /// Directory the file lands in (absolute).
    pub dir: String,
    /// Absolute final path (`dir/filename`).
    pub dest: String,
    /// Category sub-directory the file was stored in ("" when categorisation
    /// is disabled). Part of `dir`, not duplicated here for display purposes.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    pub status: JobStatus,
    /// Total size in bytes, or 0 when the server did not announce one.
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub speed_bps: u64,
    /// Number of connections the job plans to use.
    pub connections: u32,
    /// Connections currently transferring.
    pub active_connections: u32,
    /// Seconds remaining, 0 when unknown.
    pub eta_secs: u64,
    pub error: Option<String>,
    pub created_at: i64,
    pub completed_at: Option<i64>,
    /// Segment map, for progress detail views. Empty for single-stream jobs.
    pub segments: Vec<SegmentView>,
}

impl JobView {
    /// 0.0..=1.0, or 0.0 when the size is unknown.
    pub fn progress(&self) -> f32 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        (self.downloaded_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentView {
    pub index: u32,
    pub start: u64,
    pub end: u64,
    pub cursor: u64,
}

/// Parameters of `add`. Every optional field may be omitted by the caller.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AddParams {
    pub url: String,
    /// Explicit filename. When absent it is derived from
    /// `Content-Disposition`, then the URL path, then "download".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// Target directory. Defaults to the configured download directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// File-type category. When `categorize_by_type` is enabled the job is
    /// stored under `dir/<category>/` instead of `dir/`. Overrides the
    /// category that would be derived from the filename.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Extra request headers (Referer, Cookie, Authorization, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<std::collections::BTreeMap<String, String>>,
    /// Connections for this job. Clamped by the daemon's settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connections: Option<u32>,
    /// Start immediately (default true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Absolute path; created on demand.
    pub download_dir: String,
    /// Connections per job (upper bound).
    pub max_connections: u32,
    /// Jobs downloading at the same time; the rest queue.
    pub max_concurrent_jobs: u32,
    /// Global cap in bytes/second; 0 means unlimited.
    pub speed_limit_bps: u64,
    /// Never create a segment smaller than this.
    pub min_segment_bytes: u64,
    /// Re-queue interrupted jobs when the daemon starts.
    pub auto_resume: bool,
    /// Send a desktop notification when a job finishes.
    pub notify_on_complete: bool,
    /// Store downloads in per-type sub-directories (videos/, images/, …)
    /// under `download_dir` instead of the directory root.
    pub categorize_by_type: bool,
    /// User-Agent for all requests.
    pub user_agent: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: paths::download_dir().to_string_lossy().into_owned(),
            // 8 is past the point of diminishing returns for most CDNs and
            // stays polite to servers; IDM's default is also 8.
            max_connections: 8,
            max_concurrent_jobs: 3,
            speed_limit_bps: 0,
            min_segment_bytes: 1024 * 1024,
            auto_resume: true,
            notify_on_complete: true,
            categorize_by_type: false,
            user_agent: format!(
                "Mozilla/5.0 (X11; Linux x86_64) Tide/{} (+https://example.invalid/tide)",
                env!("CARGO_PKG_VERSION")
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsView {
    pub speed_bps: u64,
    pub active_jobs: u32,
    pub total_jobs: u32,
    pub downloaded_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PingInfo {
    pub version: String,
    pub pid: u32,
    pub protocol: u32,
    pub uptime_secs: u64,
    pub endpoint: String,
}

/// Unix seconds.
pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Clamp a requested connection count to a multiple of `STEP` within
/// [`MIN`, `MAX`]. The GUI and extension both present connections as a fixed
/// set of presets (4, 8, …, 32), but callers that still send arbitrary values
/// are normalised here so the stored value is always a preset.
pub const CONNECTIONS_MIN: u32 = 4;
pub const CONNECTIONS_MAX: u32 = 32;
pub const CONNECTIONS_STEP: u32 = 4;

/// Normalise a connection count to the nearest allowed preset, never below
/// [`CONNECTIONS_MIN`] and never above [`CONNECTIONS_MAX`]. A value of 0 or
/// anything smaller than the step is treated as "no preference" and returns
/// the minimum.
pub fn normalize_connections(value: u32) -> u32 {
    if value <= CONNECTIONS_MIN {
        return CONNECTIONS_MIN;
    }
    let value = value.min(CONNECTIONS_MAX);
    let steps = (value + CONNECTIONS_STEP / 2) / CONNECTIONS_STEP;
    (steps * CONNECTIONS_STEP).clamp(CONNECTIONS_MIN, CONNECTIONS_MAX)
}

/// The allowed preset connection counts, smallest first.
pub const CONNECTION_PRESETS: [u32; 8] = [4, 8, 12, 16, 20, 24, 28, 32];

/// Map a file extension (with or without the leading dot) to a category
/// directory name. Returns `None` when the type does not fit a bucket.
pub fn category_for_extension(extension: &str) -> Option<&'static str> {
    let ext = extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    match ext.as_str() {
        // Video
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v"
        | "mpg" | "mpeg" | "ts" | "m2ts" | "3gp" | "rmvb" | "vob" => Some("videos"),
        // Audio
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "oga" | "m4a" | "wma"
        | "opus" | "mid" | "midi" | "ape" | "alac" => Some("audio"),
        // Images
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "ico"
        | "tif" | "tiff" | "avif" | "heic" | "heif" | "raw" | "psd" => Some("images"),
        // Documents
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt"
        | "md" | "rtf" | "odt" | "ods" | "odp" | "csv" | "epub" | "mobi"
        | "pages" | "numbers" | "key" | "tex" => Some("documents"),
        // Archives
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "zst" | "iso"
        | "cab" | "dmg" | "pkg" | "deb" | "rpm" | "apk" | "jar" => Some("archives"),
        // Executables / installers
        "exe" | "msi" | "bat" | "cmd" | "sh" | "bin" | "appimage" | "run"
        | "ps1" | "com" | "scr" => Some("programs"),
        _ => None,
    }
}

/// Derive a category directory from a filename. Falls back to the generic
/// "others" bucket when the extension is not recognised, so every download
/// lands in a category folder when categorisation is on.
pub fn category_for_filename(filename: &str) -> &'static str {
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    category_for_extension(ext).unwrap_or("others")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_and_event_are_distinguishable() {
        let resp: ServerMessage =
            serde_json::from_str(r#"{"id":3,"ok":true,"result":{"a":1}}"#).unwrap();
        assert!(matches!(resp, ServerMessage::Response(_)));

        let ev: ServerMessage = serde_json::from_str(r#"{"event":"notice","level":"info","message":"hi"}"#)
            .unwrap();
        assert!(matches!(ev, ServerMessage::Event(Event::Notice { .. })));
    }

    #[test]
    fn add_params_only_need_a_url() {
        let p: AddParams = serde_json::from_str(r#"{"url":"https://example.com/a.bin"}"#).unwrap();
        assert_eq!(p.url, "https://example.com/a.bin");
        assert!(p.connections.is_none());
        assert!(p.headers.is_none());
    }

    #[test]
    fn status_roundtrips_as_snake_case() {
        let s = serde_json::to_string(&JobStatus::Downloading).unwrap();
        assert_eq!(s, "\"downloading\"");
        let back: JobStatus = serde_json::from_str("\"downloading\"").unwrap();
        assert_eq!(back, JobStatus::Downloading);

        let s = serde_json::to_string(&JobStatus::Cancelled).unwrap();
        assert_eq!(s, "\"cancelled\"");
        let back: JobStatus = serde_json::from_str("\"cancelled\"").unwrap();
        assert_eq!(back, JobStatus::Cancelled);
    }

    #[test]
    fn connections_normalise_to_presets() {
        assert_eq!(normalize_connections(0), 4);
        assert_eq!(normalize_connections(1), 4);
        assert_eq!(normalize_connections(3), 4);
        assert_eq!(normalize_connections(4), 4);
        assert_eq!(normalize_connections(5), 4);
        assert_eq!(normalize_connections(6), 8);
        assert_eq!(normalize_connections(8), 8);
        assert_eq!(normalize_connections(10), 12);
        assert_eq!(normalize_connections(13), 12);
        assert_eq!(normalize_connections(31), 32);
        assert_eq!(normalize_connections(32), 32);
        assert_eq!(normalize_connections(100), 32);
    }

    #[test]
    fn category_is_derived_from_extension() {
        assert_eq!(category_for_filename("movie.mkv"), "videos");
        assert_eq!(category_for_filename("song.MP3"), "audio");
        assert_eq!(category_for_filename("photo.png"), "images");
        assert_eq!(category_for_filename("report.PDF"), "documents");
        assert_eq!(category_for_filename("bundle.zip"), "archives");
        assert_eq!(category_for_filename("setup.exe"), "programs");
        assert_eq!(category_for_filename("no-extension"), "others");
        assert_eq!(category_for_filename("unknown.xyz"), "others");
        assert_eq!(category_for_extension("gz"), Some("archives"));
        assert_eq!(category_for_extension(".zip"), Some("archives"));
    }
}
