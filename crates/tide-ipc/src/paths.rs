//! Filesystem conventions, shared by every process so that the CLI, GUI and
//! browser host always agree on where the daemon socket, state and downloads
//! live.
//!
//! Rules:
//! * Nothing is written outside these directories (except the downloaded files
//!   themselves, which go where the user asks).
//! * On Linux we follow the XDG Base Directory spec and `user-dirs.dirs`, so a
//!   localised or customised `~/Downloads` is honoured instead of hard-coded.
//! * `TIDE_DATA_DIR` / `TIDE_CONFIG_DIR` / `TIDE_SOCKET` override everything,
//!   which is what the integration tests use.

use std::env;
use std::io;
use std::path::{Path, PathBuf};

/// `$HOME` on Unix, `%USERPROFILE%` on Windows.
pub fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Persistent state: job list, logs.
pub fn data_dir() -> PathBuf {
    if let Some(v) = env::var_os("TIDE_DATA_DIR") {
        return PathBuf::from(v);
    }
    #[cfg(windows)]
    {
        if let Some(v) = env::var_os("LOCALAPPDATA") {
            return PathBuf::from(v).join("Tide");
        }
        home_dir().join("AppData\\Local\\Tide")
    }
    #[cfg(target_os = "macos")]
    {
        home_dir().join("Library/Application Support/Tide")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        match env::var_os("XDG_DATA_HOME") {
            Some(v) if !v.is_empty() => PathBuf::from(v).join("tide"),
            _ => home_dir().join(".local/share/tide"),
        }
    }
}

/// User-editable configuration (settings.json).
pub fn config_dir() -> PathBuf {
    if let Some(v) = env::var_os("TIDE_CONFIG_DIR") {
        return PathBuf::from(v);
    }
    #[cfg(windows)]
    {
        if let Some(v) = env::var_os("APPDATA") {
            return PathBuf::from(v).join("Tide");
        }
        home_dir().join("AppData\\Roaming\\Tide")
    }
    #[cfg(target_os = "macos")]
    {
        home_dir().join("Library/Application Support/Tide")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        match env::var_os("XDG_CONFIG_HOME") {
            Some(v) if !v.is_empty() => PathBuf::from(v).join("tide"),
            _ => home_dir().join(".config/tide"),
        }
    }
}

/// Where the IPC socket lives. On Linux/macOS this is a per-user directory:
/// `$XDG_RUNTIME_DIR/tide` when available (tmpfs, 0700), else a private temp
/// directory keyed by uid.
#[cfg(unix)]
pub fn runtime_dir() -> PathBuf {
    if let Some(v) = env::var_os("TIDE_RUNTIME_DIR") {
        return PathBuf::from(v);
    }
    if let Some(v) = env::var_os("XDG_RUNTIME_DIR") {
        if !v.is_empty() {
            return PathBuf::from(v).join("tide");
        }
    }
    env::temp_dir().join(format!("tide-{}", user_key()))
}

#[cfg(windows)]
pub fn runtime_dir() -> PathBuf {
    // Named pipes do not live in the filesystem; this is only used for logs.
    data_dir()
}

/// Stable, non-secret per-user token for temp paths and pipe names.
fn user_key() -> String {
    if let Some(v) = env::var_os("TIDE_USER_KEY") {
        return v.to_string_lossy().into_owned();
    }
    if let Some(v) = env::var_os("USER").or_else(|| env::var_os("USERNAME")) {
        let s = v.to_string_lossy().into_owned();
        if !s.is_empty() {
            return s;
        }
    }
    // Fall back to the uid of the temp directory owner: no unsafe, no deps.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(md) = std::fs::metadata(env::temp_dir()) {
            return md.uid().to_string();
        }
    }
    "default".to_string()
}

/// Default download directory.
///
/// On Linux this honours `~/.config/user-dirs.dirs` (written by xdg-user-dirs
/// and localised by most DEs), then falls back to `~/Downloads`.
pub fn download_dir() -> PathBuf {
    if let Some(v) = env::var_os("TIDE_DOWNLOAD_DIR") {
        return PathBuf::from(v);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(dir) = xdg_user_download_dir() {
            return dir;
        }
    }
    let home = home_dir();
    let candidate = home.join("Downloads");
    if candidate.is_dir() {
        candidate
    } else {
        home
    }
}

/// Minimal parser for `XDG_DOWNLOAD_DIR="$HOME/Downloads"`.
#[cfg(all(unix, not(target_os = "macos")))]
fn xdg_user_download_dir() -> Option<PathBuf> {
    let cfg = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"));
    let text = std::fs::read_to_string(cfg.join("user-dirs.dirs")).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with("XDG_DOWNLOAD_DIR") {
            continue;
        }
        let value = line.split_once('=')?.1.trim().trim_matches('"');
        let path = value.replace("$HOME", &home_dir().to_string_lossy());
        if path.is_empty() {
            return None;
        }
        return Some(PathBuf::from(path));
    }
    None
}

/// Create a directory (and parents) with 0700 on Unix. Safe to call when the
/// directory already exists.
pub fn ensure_dir(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Never tighten a user-supplied download directory; only the private
        // runtime directory needs 0700.
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// `~` expansion for values coming from the config file or the browser.
pub fn expand_tilde(input: &str) -> PathBuf {
    let s = input.trim();
    if s == "~" {
        return home_dir();
    }
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    PathBuf::from(s)
}

/// Absolute form of a path (does not resolve symlinks or require existence).
pub fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

/// Unix socket path, or the Windows pipe name, for the daemon.
pub fn socket_path() -> PathBuf {
    if let Some(v) = env::var_os("TIDE_SOCKET") {
        return PathBuf::from(v);
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tide-{}", user_key()))
    }
    #[cfg(unix)]
    {
        let p = runtime_dir().join("tide.sock");
        // sun_path is 104 bytes on macOS, 108 on Linux. Fall back to /tmp when
        // a deep $XDG_RUNTIME_DIR would overflow it.
        if p.as_os_str().len() >= 100 {
            return env::temp_dir()
                .join(format!("tide-{}-sock", user_key()))
                .join("tide.sock");
        }
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde_expands() {
        let h = home_dir();
        assert_eq!(expand_tilde("~"), h);
        assert_eq!(expand_tilde("~/x"), h.join("x"));
        assert_eq!(expand_tilde("x/y"), PathBuf::from("x/y"));
    }

    #[test]
    fn socket_is_short_enough() {
        #[cfg(unix)]
        assert!(socket_path().as_os_str().len() < 104);
    }

    #[test]
    fn download_dir_is_absolute() {
        assert!(download_dir().is_absolute());
    }
}
