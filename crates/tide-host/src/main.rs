//! `tide-host` — the bridge between a browser and the daemon.
//!
//! Browsers can only start a native host as a child process and speak the
//! 4-byte-length-prefixed JSON protocol on stdin/stdout. This binary translates
//! that into daemon IPC, and starts the daemon if it is not running.
//!
//! It also installs the per-browser manifests (`tide-host install ...`), which
//! is the step users always get wrong, so it is one command and idempotent.
//!
//! Rules:
//! * stdout carries protocol frames only — never logs or panic messages.
//! * A crashed host just means "extension shows offline"; the daemon keeps
//!   downloading, and the extension reconnects.

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{json, Value};
use tide_ipc::spawn;
use tide_ipc::{native, ApiError, Client, AddParams, HOST_NAME};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const FIREFOX_DEFAULT_ID: &str = "tide@example.invalid";

#[derive(Parser, Debug)]
#[command(name = "tide-host", version, about = "Tide browser native-messaging host")]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Write native-messaging manifests so Chrome/Firefox may launch this host.
    #[command(
        long_about = "Write native-messaging manifests so Chrome/Firefox may launch this host.\n\nManifest locations:\n  Google Chrome   ~/.config/google-chrome/NativeMessagingHosts/com.tide.dm.json\n  Chromium        ~/.config/chromium/NativeMessagingHosts/com.tide.dm.json\n  Microsoft Edge  ~/.config/microsoft-edge/NativeMessagingHosts/com.tide.dm.json\n  Brave           ~/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.tide.dm.json\n  Firefox         ~/.mozilla/native-messaging-hosts/com.tide.dm.json\n\nOn macOS the base is ~/Library/Application Support/<vendor>/NativeMessagingHosts;\non Windows manifests live under %LOCALAPPDATA%\\Tide\\native and are registered in HKCU."
    )]
    Install {
        /// Which browser(s) to configure.
        #[arg(long, value_enum, default_value_t = Browser::All)]
        browser: Browser,
        /// Chrome/Edge extension ID (32 lowercase letters), or Firefox add-on ID.
        #[arg(long)]
        extension_id: Option<String>,
        /// Absolute path to the host binary; defaults to the running executable.
        #[arg(long)]
        host_path: Option<PathBuf>,
    },
    /// Print a manifest instead of installing it (for packaging scripts).
    Manifest {
        #[arg(long, value_enum)]
        browser: Browser,
        #[arg(long)]
        extension_id: String,
        #[arg(long)]
        host_path: Option<PathBuf>,
    },
    /// Remove installed native-messaging manifests for the given browser(s).
    Uninstall {
        /// Which browser(s) to clean up.
        #[arg(long, value_enum)]
        browser: Browser,
    },
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum Browser {
    Chrome,
    Chromium,
    Edge,
    Brave,
    Firefox,
    All,
}

fn main() {
    // Browsers start the native-messaging host with arguments of their own:
    // Chromium passes `<origin> --parent-window=<handle>` (e.g.
    // `chrome-extension://<id>/ --parent-window=0`), and Gecko passes the
    // add-on origin. These are not commands for us; parsing them with clap
    // would fail and the host would die before speaking a single frame, which
    // the browser reports as "Error when communicating with the native
    // messaging host". Detect them first and run as the host.
    let launched_by_browser = std::env::args().skip(1).any(|arg| {
        arg.starts_with("chrome-extension://")
            || arg.starts_with("moz-extension://")
            || arg.starts_with("safari-extension://")
            || arg.starts_with("--parent-window")
    });
    if launched_by_browser {
        if let Err(err) = run_native_host() {
            eprintln!("tide-host: {err}");
            std::process::exit(1);
        }
        return;
    }

    let args = Args::parse();
    match args.command {
        Some(Command::Install {
            browser,
            extension_id,
            host_path,
        }) => {
            if let Err(err) = install(browser, extension_id, host_path) {
                eprintln!("tide-host: {err}");
                std::process::exit(1);
            }
        }
        Some(Command::Manifest {
            browser,
            extension_id,
            host_path,
        }) => {
            let host_path = host_path
                .or_else(|| std::env::current_exe().ok())
                .unwrap_or_else(|| PathBuf::from("tide-host"));
            match manifest_for(browser, &extension_id, &host_path) {
                Ok((_, value)) => println!("{}", serde_json::to_string_pretty(&value).unwrap()),
                Err(err) => {
                    eprintln!("tide-host: {err}");
                    std::process::exit(1);
                }
            }
        }
        Some(Command::Uninstall { browser }) => {
            if let Err(err) = uninstall(browser) {
                eprintln!("tide-host: {err}");
                std::process::exit(1);
            }
        }
        None => {
            if let Err(err) = run_native_host() {
                eprintln!("tide-host: {err}");
                std::process::exit(1);
            }
        }
    }
}

fn run_native_host() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        // Best effort: the extension showing "offline" is better than failing
        // the port and having Chrome report a crashed host.
        let _ = spawn::ensure_daemon(Duration::from_secs(8)).await;
        let mut stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let mut client: Option<Client> = None;

        while let Some(message) = native::read_json(&mut stdin).await? {
            let reply = handle(&mut client, message).await;
            native::write_json(&mut stdout, &reply).await?;
        }
        Ok(())
    })
}

async fn handle(client: &mut Option<Client>, message: Value) -> Value {
    let kind = message
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let result: Result<Value, ApiError> = match kind.as_str() {
        "ping" => {
            // Report real reachability, not "have we opened a socket yet": the
            // extension lights its badge from this bit.
            let connected = connection(client).await.is_ok();
            Ok(json!({
                "type": "pong",
                "version": VERSION,
                "daemon": connected,
                "protocol": tide_ipc::PROTOCOL_VERSION,
            }))
        }
        "add" => add_job(client, message).await,
        "list" => list_jobs(client).await,
        "pause" => simple(client, message, "pause").await,
        "resume" => simple(client, message, "resume").await,
        "retry" => simple(client, message, "retry").await,
        "cancel" => simple(client, message, "cancel").await,
        "remove" => remove_job(client, message).await,
        "settings" => settings(client).await,
        "set-settings" => set_settings(client, message).await,
        "open" => open_ui().map(|_| json!({"ok": true})),
        "open_file" => open_job_path(client, message, true).await,
        "open_dir" => open_job_path(client, message, false).await,
        other => Err(ApiError::new(
            "unsupported",
            format!("unknown native message `{other}`"),
        )),
    };

    match result {
        Ok(mut value) => {
            if value.get("type").is_none() {
                value["type"] = json!("ok");
            }
            value
        }
        Err(err) => json!({
            "type": "error",
            "code": err.code,
            "message": err.message,
        }),
    }
}

async fn connection(client: &mut Option<Client>) -> Result<&mut Client, ApiError> {
    if client.is_none() {
        spawn::ensure_daemon(Duration::from_secs(6)).await?;
        *client = Some(Client::connect().await?);
    }
    Ok(client.as_mut().expect("client was just created"))
}

async fn add_job(client: &mut Option<Client>, message: Value) -> Result<Value, ApiError> {
    let params: AddParams = serde_json::from_value(message)
        .map_err(|e| ApiError::invalid_params(format!("invalid add request: {e}")))?;
    let job = connection(client).await?.add(&params).await?;
    Ok(json!({"type": "added", "ok": true, "job": job}))
}

async fn list_jobs(client: &mut Option<Client>) -> Result<Value, ApiError> {
    let connection = connection(client).await?;
    let jobs = connection.list().await?;
    let stats = connection.stats().await?;
    Ok(json!({"type": "jobs", "jobs": jobs, "stats": stats}))
}

async fn simple(
    client: &mut Option<Client>,
    message: Value,
    method: &str,
) -> Result<Value, ApiError> {
    let id = message
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid_params("missing `id`"))?;
    let connection = connection(client).await?;
    let job = match method {
        "pause" => connection.pause(id).await?,
        "resume" => connection.resume(id).await?,
        "retry" => connection.retry(id).await?,
        "cancel" => connection.cancel(id).await?,
        _ => return Err(ApiError::new("unsupported", "unknown operation")),
    };
    Ok(json!({"type": "ok", "job": job}))
}

async fn remove_job(client: &mut Option<Client>, message: Value) -> Result<Value, ApiError> {
    let id = message
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid_params("missing `id`"))?;
    let delete_files = message
        .get("delete_files")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    connection(client).await?.remove(id, delete_files).await?;
    Ok(json!({"type": "ok"}))
}

async fn settings(client: &mut Option<Client>) -> Result<Value, ApiError> {
    let settings = connection(client).await?.settings().await?;
    Ok(json!({"type": "settings", "settings": settings}))
}

async fn set_settings(client: &mut Option<Client>, message: Value) -> Result<Value, ApiError> {
    let patch = message
        .get("settings")
        .cloned()
        .ok_or_else(|| ApiError::invalid_params("missing `settings` patch"))?;
    let settings = connection(client).await?.set_settings(patch).await?;
    Ok(json!({"type": "settings", "settings": settings}))
}

/// Open a finished job's file (`open_file`) or its folder (`open_dir`).
/// Looks the job up via the daemon so any snapshot has the final `dest`.
async fn open_job_path(
    client: &mut Option<Client>,
    message: Value,
    open_file: bool,
) -> Result<Value, ApiError> {
    let id = message
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid_params("missing `id`"))?;
    let connection = connection(client).await?;
    let jobs = connection.list().await?;
    let job = jobs
        .iter()
        .find(|job| job.id == id)
        .ok_or_else(|| ApiError::new("not_found", "任务不存在或已清除"))?;
    if job.status != tide_ipc::JobStatus::Completed {
        return Err(ApiError::new(
            "invalid_state",
            "仅在任务完成后才能打开文件或所在位置",
        ));
    }
    let path = std::path::Path::new(&job.dest);
    if open_file {
        spawn::open_path(path)
            .map_err(|e| ApiError::new("open_failed", format!("无法打开文件：{e}")))?;
    } else {
        spawn::reveal(path)
            .map_err(|e| ApiError::new("open_failed", format!("无法打开所在位置：{e}")))?;
    }
    Ok(json!({"type": "ok"}))
}

fn open_ui() -> Result<(), ApiError> {
    if let Some(gui) = sibling("tide-gui") {
        let mut command = std::process::Command::new(gui);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        command
            .spawn()
            .map_err(|e| ApiError::new("spawn", e.to_string()))?;
        return Ok(());
    }
    spawn::open_path(&tide_ipc::paths::download_dir())
        .map_err(|e| ApiError::new("io", e.to_string()))
}

fn sibling(name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let candidate = dir.join(if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    });
    candidate.is_file().then_some(candidate)
}

// ---------------------------------------------------------------------------
// Manifest installation
// ---------------------------------------------------------------------------

fn install(
    browser: Browser,
    extension_id: Option<String>,
    host_path: Option<PathBuf>,
) -> anyhow::Result<()> {
    let host_path = match host_path {
        Some(path) => path,
        None => std::env::current_exe()?,
    };
    let host_path = std::fs::canonicalize(&host_path).unwrap_or(host_path);
    let mut targets = Vec::new();
    match browser {
        Browser::All => targets.extend([
            Browser::Chrome,
            Browser::Chromium,
            Browser::Edge,
            Browser::Brave,
            Browser::Firefox,
        ]),
        single => targets.push(single),
    }

    let mut installed = 0usize;
    for target in targets {
        let id = match target {
            Browser::Firefox => extension_id
                .clone()
                .unwrap_or_else(|| FIREFOX_DEFAULT_ID.to_string()),
            _ => match extension_id.clone() {
                Some(id) => id,
                None => {
                    eprintln!(
                        "skipping {:?}: pass --extension-id (chrome://extensions shows it)",
                        target
                    );
                    continue;
                }
            },
        };
        let (path, manifest) = manifest_for(target, &id, &host_path)?;
        write_manifest(&path, &manifest)?;
        println!("installed {} -> {}", label(target), path.display());
        installed += 1;
    }

    if installed == 0 {
        anyhow::bail!("nothing was installed; an extension id is required for Chromium browsers");
    }
    println!("\nReload the extension in the browser (chrome://extensions → reload).");
    Ok(())
}

fn label(browser: Browser) -> &'static str {
    match browser {
        Browser::Chrome => "Google Chrome",
        Browser::Chromium => "Chromium",
        Browser::Edge => "Microsoft Edge",
        Browser::Brave => "Brave",
        Browser::Firefox => "Firefox",
        Browser::All => "all browsers",
    }
}

/// Deletes the manifest for each requested browser. Missing files are fine
/// (idempotent uninstall); anything we cannot stat or delete is an error.
fn uninstall(browser: Browser) -> anyhow::Result<()> {
    let mut targets = Vec::new();
    match browser {
        Browser::All => targets.extend([
            Browser::Chrome,
            Browser::Chromium,
            Browser::Edge,
            Browser::Brave,
            Browser::Firefox,
        ]),
        single => targets.push(single),
    }

    let mut removed = 0usize;
    for target in targets {
        let path = native_manifest_path(target)?;
        match std::fs::remove_file(&path) {
            Ok(()) => {
                println!("removed {} -> {}", label(target), path.display());
                removed += 1;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!("not installed: {}", path.display());
            }
            Err(e) => return Err(anyhow::anyhow!("cannot remove {}: {e}", path.display())),
        }
    }
    println!(
        "uninstall complete ({} manifest(s) removed). Restart the browser so it drops the host.",
        removed
    );
    Ok(())
}

fn manifest_for(
    browser: Browser,
    extension_id: &str,
    host_path: &Path,
) -> anyhow::Result<(PathBuf, Value)> {
    let path = host_path.to_string_lossy().into_owned();
    match browser {
        Browser::Firefox => {
            let manifest = json!({
                "name": HOST_NAME,
                "description": "Tide download manager",
                "path": path,
                "type": "stdio",
                "allowed_extensions": [extension_id],
            });
            Ok((native_manifest_path(Browser::Firefox)?, manifest))
        }
        Browser::Chrome | Browser::Chromium | Browser::Edge | Browser::Brave => {
            if extension_id.len() != 32
                || !extension_id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            {
                anyhow::bail!(
                    "`{extension_id}` does not look like a Chromium extension ID (32 chars a-p)"
                );
            }
            let manifest = json!({
                "name": HOST_NAME,
                "description": "Tide download manager",
                "path": path,
                "type": "stdio",
                "allowed_origins": [format!("chrome-extension://{extension_id}/")],
            });
            Ok((native_manifest_path(browser)?, manifest))
        }
        Browser::All => unreachable!("All is expanded before this call"),
    }
}

/// Where the browser looks for `<HOST_NAME>.json`.
fn native_manifest_path(browser: Browser) -> anyhow::Result<PathBuf> {
    let file = format!("{HOST_NAME}.json");
    let home = tide_ipc::paths::home_dir();

    #[cfg(target_os = "linux")]
    {
        let base = match browser {
            Browser::Chrome => home.join(".config/google-chrome/NativeMessagingHosts"),
            Browser::Chromium => home.join(".config/chromium/NativeMessagingHosts"),
            Browser::Edge => home.join(".config/microsoft-edge/NativeMessagingHosts"),
            Browser::Brave => {
                home.join(".config/BraveSoftware/Brave-Browser/NativeMessagingHosts")
            }
            Browser::Firefox => home.join(".mozilla/native-messaging-hosts"),
            Browser::All => unreachable!(),
        };
        Ok(base.join(file))
    }

    #[cfg(target_os = "macos")]
    {
        let base = match browser {
            Browser::Chrome => home.join("Library/Application Support/Google/Chrome/NativeMessagingHosts"),
            Browser::Chromium => home.join("Library/Application Support/Chromium/NativeMessagingHosts"),
            Browser::Edge => home.join("Library/Application Support/Microsoft Edge/NativeMessagingHosts"),
            Browser::Brave => home.join("Library/Application Support/BraveSoftware/Brave-Browser/NativeMessagingHosts"),
            Browser::Firefox => home.join("Library/Application Support/Mozilla/NativeMessagingHosts"),
            Browser::All => unreachable!(),
        };
        Ok(base.join(file))
    }

    #[cfg(windows)]
    {
        // Chromium reads the manifest path from the registry; the JSON itself can
        // live anywhere readable, so keep all of them under the app data dir.
        let base = home.join("AppData/Local/Tide/native");
        Ok(base.join(format!("{browser:?}.{file}").to_lowercase()))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (browser, file);
        anyhow::bail!("native messaging is not implemented for this platform")
    }
}

fn write_manifest(path: &Path, manifest: &Value) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_vec_pretty(manifest)?;
    std::fs::write(path, text)?;

    #[cfg(windows)]
    {
        // Chromium on Windows discovers hosts through the registry, not through a
        // directory, so write the key that points at the JSON we just created.
        let key = registry_key_for(path)?;
        let status = std::process::Command::new("reg")
            .args(["add", &key, "/ve", "/t", "REG_SZ", "/d"])
            .arg(path)
            .arg("/f")
            .status()?;
        if !status.success() {
            anyhow::bail!("`reg add {key}` failed with {status}");
        }
    }
    Ok(())
}

#[cfg(windows)]
fn registry_key_for(manifest: &Path) -> anyhow::Result<String> {
    let name = manifest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let vendor = if name.contains("firefox") {
        "Mozilla"
    } else if name.contains("edge") {
        "Microsoft\\Edge"
    } else if name.contains("brave") {
        "BraveSoftware\\Brave-Browser"
    } else if name.contains("chromium") {
        "Chromium"
    } else {
        "Google\\Chrome"
    };
    Ok(format!(
        "HKCU\\Software\\{vendor}\\NativeMessagingHosts\\{HOST_NAME}"
    ))
}
