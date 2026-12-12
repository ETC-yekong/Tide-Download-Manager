//! Finding and starting the daemon, and opening files with the desktop's
//! default handler.
//!
//! Browsers and terminals start clients in arbitrary environments (no session
//! bus, no `PATH` entry for the install dir), so discovery is deliberately
//! boring: an explicit override, then a sibling of the current executable, then
//! `PATH`.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::{ApiError, Endpoint};

/// Name of the daemon executable on this platform.
pub fn daemon_name() -> &'static str {
    if cfg!(windows) {
        "tided.exe"
    } else {
        "tided"
    }
}

/// Locate `tided`.
pub fn daemon_binary() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("TIDE_DAEMON") {
        let p = PathBuf::from(v);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(daemon_name());
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(daemon_name()))
        .find(|p| p.is_file())
}

/// Start the daemon if it is not already reachable, then wait until it accepts
/// connections. Idempotent and safe to race (the daemon is single-instance).
pub async fn ensure_daemon(wait: Duration) -> Result<(), ApiError> {
    let endpoint = Endpoint::discover();
    if endpoint.connect().await.is_ok() {
        return Ok(());
    }

    let exe = daemon_binary().ok_or_else(|| {
        ApiError::new(
            "daemon_missing",
            "cannot find `tided` next to this binary or on PATH",
        )
    })?;

    let mut cmd = std::process::Command::new(&exe);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Detach from the launching terminal's process group so a closed terminal
    // or a Ctrl-C in the browser's shell does not take the daemon with it.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// CREATE_NO_WINDOW
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn().map_err(|e| {
        ApiError::new(
            "daemon_spawn",
            format!("failed to start {}: {e}", exe.display()),
        )
    })?;

    let deadline = tokio::time::Instant::now() + wait;
    loop {
        if endpoint.connect().await.is_ok() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(ApiError::new(
                "daemon_timeout",
                "the daemon did not become ready in time",
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Open a file or directory with the platform's default handler, without
/// pulling in a toolkit dependency.
pub fn open_path(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(path);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(path);
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

/// Reveal a completed file: open its parent directory on Unix, select the file
/// on Windows/macOS where the shell supports it.
pub fn reveal(path: &Path) -> io::Result<()> {
    let dir = path.parent().unwrap_or(path);
    open_path(dir)
}
