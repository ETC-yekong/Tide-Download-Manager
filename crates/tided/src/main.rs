//! `tided` — the always-on Tide daemon.
//!
//! Responsibilities:
//! * own the engine and the queue (survives browser/CLI exits),
//! * serve the newline-JSON IPC protocol on a per-user socket,
//! * enforce single-instance behaviour via the socket bind,
//! * persist state on every mutation and shut down cleanly on SIGTERM.
//!
//! It has no GUI dependencies, so it starts in a few milliseconds and idles at
//! ~0 % CPU: the accept loop is a single epoll wait.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use serde_json::{json, Value};
use tide_core::manager::{load_settings, default_settings_path};
use tide_core::Manager;
use tide_ipc::{
    methods, AddParams, ApiError, Endpoint, Event, PingInfo, Request, Response, Settings,
    MAX_FRAME_BYTES,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Notify};
use tokio::time::sleep;

#[derive(Parser, Debug)]
#[command(
    name = "tided",
    version,
    about = "Tide download daemon (residents in the background, serves the browser extension and CLI)"
)]
struct Args {
    /// IPC endpoint: Unix socket path or Windows pipe name.
    #[arg(long, env = "TIDE_SOCKET", value_name = "PATH")]
    socket: Option<PathBuf>,

    /// State directory (queue, logs).
    #[arg(long, env = "TIDE_DATA_DIR", value_name = "DIR")]
    data_dir: Option<PathBuf>,

    /// Configuration directory (settings.json).
    #[arg(long, env = "TIDE_CONFIG_DIR", value_name = "DIR")]
    config_dir: Option<PathBuf>,

    /// Log filter, e.g. `info`, `tide_core=debug`.
    #[arg(long, env = "TIDE_LOG", default_value = "info")]
    log: String,

    /// Remove the socket and exit after a clean shutdown.
    #[arg(long, hide = true)]
    cleanup: bool,
}

struct State {
    manager: Arc<Manager>,
    shutdown: Arc<Notify>,
    endpoint: String,
    started: Instant,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    let filter = tracing_subscriber::EnvFilter::try_new(&args.log)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    let data_dir = args.data_dir.unwrap_or_else(tide_ipc::paths::data_dir);
    let config_dir = args.config_dir.unwrap_or_else(tide_ipc::paths::config_dir);
    let settings_path = config_dir.join("settings.json");
    std::fs::create_dir_all(&config_dir).ok();

    let mut settings: Settings = load_settings(&settings_path).await;
    if settings.download_dir.trim().is_empty() {
        settings.download_dir = tide_ipc::paths::download_dir()
            .to_string_lossy()
            .into_owned();
    }

    let manager = Manager::load(settings, data_dir.clone(), settings_path.clone()).await?;

    let endpoint = match args.socket {
        Some(path) => Endpoint::from_path(path),
        None => Endpoint::discover(),
    };
    let listener = match endpoint.bind().await {
        Ok(listener) => listener,
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            // Another daemon is alive. Not an error: the CLI/host just wanted one
            // to exist.
            tracing::info!("a Tide daemon is already running at {endpoint}");
            return Ok(());
        }
        Err(err) => return Err(err.into()),
    };

    let state = Arc::new(State {
        manager,
        shutdown: Arc::new(Notify::new()),
        endpoint: endpoint.to_string(),
        started: Instant::now(),
    });

    tracing::info!(
        endpoint = %state.endpoint,
        data_dir = %data_dir.display(),
        config = %settings_path.display(),
        version = env!("CARGO_PKG_VERSION"),
        "tide daemon listening"
    );

    #[cfg(unix)]
    spawn_sighup_ignorer();

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok(stream) => {
                        let state = state.clone();
                        tokio::spawn(async move {
                            if let Err(err) = serve(stream, state).await {
                                tracing::debug!(error = %err, "client connection ended");
                            }
                        });
                    }
                    Err(err) => tracing::warn!(error = %err, "accept failed"),
                }
            }
            _ = state.shutdown.notified() => {
                tracing::info!("shutdown requested over IPC");
                break;
            }
            _ = shutdown_signal() => {
                tracing::info!("terminating on signal");
                break;
            }
        }
    }

    state.manager.shutdown().await;
    // Give the writer task a moment to flush the reply to `shutdown`.
    sleep(Duration::from_millis(120)).await;
    drop(listener);
    if args.cleanup {
        #[cfg(unix)]
        {
            let Endpoint::Unix(path) = &endpoint;
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// A daemon started from a terminal must not die when that terminal closes.
#[cfg(unix)]
fn spawn_sighup_ignorer() {
    use tokio::signal::unix::{signal, SignalKind};
    tokio::spawn(async move {
        if let Ok(mut hup) = signal(SignalKind::hangup()) {
            loop {
                hup.recv().await;
                tracing::debug!("ignoring SIGHUP");
            }
        }
    });
}

async fn serve(stream: tide_ipc::BoxStream, state: Arc<State>) -> std::io::Result<()> {
    let (read_half, write_half) = tokio::io::split(stream);

    // A dedicated writer task keeps ordering between responses and events and
    // means the read side never has to hold the write half across an await.
    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>(256);
    let writer = tokio::spawn(write_loop(write_half, out_rx));

    // A dedicated reader task avoids cancelling `read_line` (which can lose
    // bytes already consumed into its String) when an event is also ready.
    let (req_tx, mut req_rx) = mpsc::channel::<Request>(64);
    tokio::spawn(read_requests(BufReader::new(read_half), req_tx));

    let mut events = state.manager.subscribe();
    let mut subscribed = false;

    loop {
        tokio::select! {
            maybe = req_rx.recv() => {
                let Some(request) = maybe else { break };
                let id = request.id;
                if request.method == methods::SUBSCRIBE {
                    if !subscribed {
                        subscribed = true;
                        let hello = Event::Hello {
                            version: env!("CARGO_PKG_VERSION").to_string(),
                            pid: std::process::id(),
                            protocol: tide_ipc::PROTOCOL_VERSION,
                        };
                        if send(&out_tx, &hello).await.is_err() {
                            break;
                        }
                    }
                    if send(&out_tx, &Response::ok(id, json!({"ok": true}))).await.is_err() {
                        break;
                    }
                    continue;
                }

                let response = match dispatch(&state, &request.method, request.params).await {
                    Ok(value) => Response::ok(id, value),
                    Err(err) => Response::err(id, err),
                };
                if send(&out_tx, &response).await.is_err() {
                    break;
                }
            }
            event = events.recv(), if subscribed => {
                match event {
                    Ok(event) => {
                        if send(&out_tx, &event).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "client is slow; dropped events");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    drop(out_tx);
    let _ = writer.await;
    Ok(())
}

async fn write_loop<W: AsyncWriteExt + Unpin>(mut writer: W, mut rx: mpsc::Receiver<Vec<u8>>) {
    while let Some(mut frame) = rx.recv().await {
        frame.push(b'\n');
        if writer.write_all(&frame).await.is_err() {
            break;
        }
        if writer.flush().await.is_err() {
            break;
        }
    }
}

async fn send(tx: &mpsc::Sender<Vec<u8>>, message: &impl serde::Serialize) -> Result<(), ()> {
    let bytes = serde_json::to_vec(message).map_err(|_| ())?;
    tx.send(bytes).await.map_err(|_| ())
}

async fn read_requests<R: AsyncBufReadExt + Unpin>(mut reader: R, tx: mpsc::Sender<Request>) {
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed.len() > MAX_FRAME_BYTES {
                    tracing::warn!("dropping an oversized request frame");
                    continue;
                }
                match serde_json::from_str::<Request>(trimmed) {
                    Ok(request) => {
                        if tx.send(request).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => tracing::debug!(error = %err, "ignoring malformed request"),
                }
            }
            Err(err) => {
                tracing::debug!(error = %err, "client read failed");
                break;
            }
        }
    }
}

#[derive(serde::Deserialize)]
struct IdParams {
    id: String,
}

#[derive(serde::Deserialize)]
struct RemoveParams {
    id: String,
    #[serde(default)]
    delete_files: bool,
}

async fn dispatch(state: &State, method: &str, params: Value) -> Result<Value, ApiError> {
    let manager = &state.manager;
    match method {
        methods::PING => to_value(&PingInfo {
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            protocol: tide_ipc::PROTOCOL_VERSION,
            uptime_secs: state.started.elapsed().as_secs(),
            endpoint: state.endpoint.clone(),
        }),
        methods::ADD => {
            let params: AddParams = from_value(params)?;
            to_value(&manager.add(params).await?)
        }
        methods::LIST => to_value(&manager.list().await),
        methods::GET => {
            let params: IdParams = from_value(params)?;
            to_value(&manager.get(&params.id).await?)
        }
        methods::PAUSE => {
            let params: IdParams = from_value(params)?;
            to_value(&manager.pause(&params.id).await?)
        }
        methods::RESUME => {
            let params: IdParams = from_value(params)?;
            to_value(&manager.resume(&params.id).await?)
        }
        methods::RETRY => {
            let params: IdParams = from_value(params)?;
            to_value(&manager.retry(&params.id).await?)
        }
        methods::CANCEL => {
            let params: IdParams = from_value(params)?;
            to_value(&manager.cancel(&params.id).await?)
        }
        methods::REMOVE => {
            let params: RemoveParams = from_value(params)?;
            manager.remove(&params.id, params.delete_files).await?;
            Ok(Value::Null)
        }
        methods::PAUSE_ALL => {
            manager.pause_all().await?;
            Ok(Value::Null)
        }
        methods::RESUME_ALL => {
            manager.resume_all().await?;
            Ok(Value::Null)
        }
        methods::SETTINGS_GET => to_value(&manager.settings().await),
        methods::SETTINGS_SET => to_value(&manager.update_settings(params).await?),
        methods::STATS => to_value(&manager.stats().await),
        methods::SHUTDOWN => {
            state.shutdown.notify_waiters();
            Ok(json!({"ok": true}))
        }
        methods::SUBSCRIBE => Ok(json!({"ok": true})),
        other => Err(ApiError::new(
            "unsupported",
            format!("unknown method `{other}`"),
        )),
    }
}

fn to_value<T: serde::Serialize>(value: &T) -> Result<Value, ApiError> {
    serde_json::to_value(value).map_err(|e| ApiError::internal(e.to_string()))
}

fn from_value<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, ApiError> {
    serde_json::from_value(value).map_err(|e| ApiError::invalid_params(e.to_string()))
}

/// Re-exported for tests / tooling: the daemon's default settings file.
#[allow(dead_code)]
pub fn settings_file() -> PathBuf {
    default_settings_path(&tide_ipc::paths::config_dir())
}
