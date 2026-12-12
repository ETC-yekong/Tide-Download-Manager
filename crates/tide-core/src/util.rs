//! Small, dependency-free helpers: human formatting, filename derivation and
//! sanitisation (the same rules serve Linux, macOS and Windows), and positional
//! file writes that work on every platform.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use url::Url;

pub use tide_ipc::paths::{absolutize, expand_tilde};

// ---------------------------------------------------------------------------
// Formatting (shared by CLI and GUI so numbers agree)
// ---------------------------------------------------------------------------

const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];

pub fn human_bytes(n: u64) -> String {
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

pub fn human_speed(bps: u64) -> String {
    if bps == 0 {
        return "0 B/s".to_string();
    }
    let mut value = bps as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bps} B/s")
    } else {
        format!("{value:.1} {}/s", UNITS[unit])
    }
}

pub fn human_eta(secs: u64) -> String {
    if secs == 0 {
        return "--".to_string();
    }
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// `12.3 MB/s · 1m 20s remaining`
pub fn human_progress(downloaded: u64, total: u64, speed: u64) -> String {
    if total == 0 {
        return format!("{} · {}", human_bytes(downloaded), human_speed(speed));
    }
    let pct = (downloaded as f64 / total as f64 * 100.0).min(100.0);
    let eta = if speed > 0 {
        human_eta(total.saturating_sub(downloaded) / speed)
    } else {
        "--".to_string()
    };
    format!(
        "{pct:.1}% · {} / {} · {} · {eta}",
        human_bytes(downloaded),
        human_bytes(total),
        human_speed(speed)
    )
}

// ---------------------------------------------------------------------------
// Filenames
// ---------------------------------------------------------------------------

/// Best-effort name from the URL path, percent-decoded.
pub fn filename_from_url(url: &Url) -> Option<String> {
    let last = url.path_segments()?.filter(|s| !s.is_empty()).next_back()?;
    let decoded = percent_decode(last);
    sanitize_filename(&decoded)
}

/// Parse `Content-Disposition`, preferring the RFC 5987 `filename*` form.
///
/// Handles `filename*=UTF-8''na%C3%AFve.txt` and `filename="plain.txt"`.
pub fn filename_from_content_disposition(value: &str) -> Option<String> {
    let mut plain: Option<String> = None;
    for part in value.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("filename*=") {
            let rest = rest.trim().trim_matches('"');
            // charset'language'percent-encoded-value
            let mut pieces = rest.splitn(3, '\'');
            let _charset = pieces.next();
            let _lang = pieces.next();
            let encoded = pieces.next().unwrap_or(rest);
            let decoded = percent_decode(encoded);
            if let Some(name) = sanitize_filename(&decoded) {
                return Some(name);
            }
        } else if let Some(rest) = part.strip_prefix("filename=") {
            let raw = rest.trim().trim_matches('"').replace("\\\"", "\"");
            plain = sanitize_filename(&raw);
        }
    }
    plain
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = &input[i + 1..i + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Sanitise a category name into a safe, predictable directory component:
/// lowercase, with only `[a-z0-9_-]` allowed and any other character replaced
/// by `_`. Used for the per-type sub-directories under `download_dir`.
pub fn sanitize_category(raw: &str) -> String {
    const FALLBACK: &str = "others";
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return FALLBACK.to_string();
    }
    let cleaned: String = trimmed
        .chars()
        .map(|ch| {
            if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_' {
                ch
            } else if ch.is_ascii_uppercase() {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(['_', '-']);
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return FALLBACK.to_string();
    }
    cleaned.to_string()
}

/// Make an arbitrary string safe as a single path component on Linux, macOS and
/// Windows. Returns `None` when nothing usable is left.
pub fn sanitize_filename(raw: &str) -> Option<String> {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .trim()
        .trim_matches('\u{0}');

    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    // Windows silently strips trailing dots and spaces, which makes the real
    // path differ from the one we recorded. Normalise instead.
    let cleaned = cleaned.trim().trim_end_matches(['.', ' ']).trim_start();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return None;
    }

    // Reserved DOS device names are still special on Windows 11.
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = cleaned.split('.').next().unwrap_or("").to_ascii_uppercase();
    let cleaned = if RESERVED.contains(&stem.as_str()) {
        format!("_{cleaned}")
    } else {
        cleaned.to_string()
    };

    Some(truncate_at_char_boundary(&cleaned, 200))
}

fn truncate_at_char_boundary(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    // Keep the extension: "verylongname.mkv" -> "verylong….mkv"
    let (stem, ext) = match s.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && ext.len() <= 16 => (stem, Some(ext)),
        _ => (s, None),
    };
    let ext_part = ext.map(|e| format!(".{e}")).unwrap_or_default();
    let budget = max_bytes.saturating_sub(ext_part.len()).max(1);
    let mut end = budget.min(stem.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &stem[..end], ext_part)
}

/// `dir/name`, or `dir/name (1)`, `dir/name (2)`... when the target, a partial
/// download or its metadata already exists.
pub fn unique_destination(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if is_free(&candidate) {
        return candidate;
    }
    let (stem, ext) = match filename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (filename, String::new()),
    };
    for n in 1..10_000 {
        let candidate = dir.join(format!("{stem} ({n}){ext}"));
        if is_free(&candidate) {
            return candidate;
        }
    }
    // Pathological: fall back to the id-less name; the caller will surface an IO
    // error rather than looping forever.
    dir.join(filename)
}

fn is_free(dest: &Path) -> bool {
    !dest.exists()
        && !sidecar(dest, "tidepart").exists()
        && !sidecar(dest, "tidemeta").exists()
}

/// Sidecar paths live next to the destination, so resuming works even if the
/// data directory is lost, and a completed download leaves no litter.
pub fn sidecar(dest: &Path, suffix: &str) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

/// Where a job's bytes live: the requested directory plus the resolved,
/// de-duplicated filename. Partial data and resume metadata are siblings of the
/// final file, so a finished download leaves no extra state behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    pub dir: PathBuf,
    pub filename: String,
}

impl Destination {
    pub fn dest(&self) -> PathBuf {
        self.dir.join(&self.filename)
    }

    pub fn part(&self) -> PathBuf {
        sidecar(&self.dest(), "tidepart")
    }

    pub fn meta(&self) -> PathBuf {
        sidecar(&self.dest(), "tidemeta")
    }
}

// ---------------------------------------------------------------------------
// Positional writes
// ---------------------------------------------------------------------------

/// Write `buf` at `offset` without changing the file cursor. Segments run
/// concurrently on one file, so `seek + write` would race; `pwrite`/`seek_write`
/// does not.
pub fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_at(buf, offset)?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        file.seek_write(buf, offset)?;
    }
    Ok(())
}

/// True when `path` ends with the given sidecar suffix.
pub fn is_sidecar(path: &Path, suffix: &str) -> bool {
    path.to_string_lossy().ends_with(&format!(".{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_sizes() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1024), "1.00 KB");
        assert_eq!(human_bytes(1536), "1.50 KB");
        assert_eq!(human_bytes(1024 * 1024 * 3), "3.00 MB");
        assert_eq!(human_speed(0), "0 B/s");
        assert_eq!(human_speed(2048), "2.0 KB/s");
        assert_eq!(human_eta(0), "--");
        assert_eq!(human_eta(45), "45s");
        assert_eq!(human_eta(125), "2m 05s");
        assert_eq!(human_eta(7200), "2h 00m");
    }

    #[test]
    fn extracts_filename_from_url() {
        let u = Url::parse("https://example.com/files/My%20Movie.mkv?token=1").unwrap();
        assert_eq!(filename_from_url(&u).as_deref(), Some("My Movie.mkv"));
        let u = Url::parse("https://example.com/").unwrap();
        assert_eq!(filename_from_url(&u), None);
    }

    #[test]
    fn parses_content_disposition() {
        assert_eq!(
            filename_from_content_disposition("attachment; filename=\"report.pdf\"")
                .as_deref(),
            Some("report.pdf")
        );
        assert_eq!(
            filename_from_content_disposition(
                "attachment; filename=fallback.txt; filename*=UTF-8''na%C3%AFve.txt"
            )
            .as_deref(),
            Some("naïve.txt")
        );
    }

    #[test]
    fn sanitizes_hostile_names() {
        assert_eq!(sanitize_filename("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(sanitize_filename("a:b*c?.txt").as_deref(), Some("a_b_c_.txt"));
        assert_eq!(sanitize_filename("CON").as_deref(), Some("_CON"));
        assert_eq!(sanitize_filename("   ...   "), None);
        assert_eq!(sanitize_filename(""), None);
        assert_eq!(sanitize_filename(".."), None);
    }

    #[test]
    fn sanitizes_categories() {
        assert_eq!(sanitize_category("Videos"), "videos");
        assert_eq!(sanitize_category("  Documents  "), "documents");
        assert_eq!(sanitize_category("My Stuff"), "my_stuff");
        assert_eq!(sanitize_category("../../etc"), "etc");
        assert_eq!(sanitize_category(""), "others");
        assert_eq!(sanitize_category("___"), "others");
        assert_eq!(sanitize_category(".."), "others");
    }

    #[test]
    fn truncates_but_keeps_extension() {
        let long = format!("{}.mkv", "x".repeat(400));
        let out = sanitize_filename(&long).unwrap();
        assert!(out.len() <= 200);
        assert!(out.ends_with(".mkv"));
    }

    #[test]
    fn sidecars_are_siblings() {
        let p = PathBuf::from("/tmp/a.mkv");
        assert_eq!(sidecar(&p, "tidepart"), PathBuf::from("/tmp/a.mkv.tidepart"));
    }
}
