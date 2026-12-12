//! Transport abstraction: a newline-framed JSON stream over a Unix domain
//! socket (Linux/macOS) or a named pipe (Windows).
//!
//! Keeping this in one place means the daemon, CLI, GUI and native host all get
//! the same socket permissions, stale-socket handling and Windows behaviour.

use std::io;
use std::path::PathBuf;

use tokio::io::{AsyncRead, AsyncWrite};

use crate::paths;

/// Object-safe alias so `Box<dyn Stream>` can be used as a connection.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
pub type BoxStream = Box<dyn Stream>;

/// How to reach the daemon.
#[derive(Debug, Clone)]
pub enum Endpoint {
    #[cfg(unix)]
    Unix(PathBuf),
    #[cfg(windows)]
    Pipe(String),
}

impl Default for Endpoint {
    fn default() -> Self {
        Self::discover()
    }
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(unix)]
            Endpoint::Unix(p) => write!(f, "{}", p.display()),
            #[cfg(windows)]
            Endpoint::Pipe(n) => write!(f, "{n}"),
        }
    }
}

impl Endpoint {
    /// Honour `TIDE_SOCKET`, otherwise the platform default.
    pub fn discover() -> Self {
        let p = paths::socket_path();
        Self::from_path(p)
    }

    pub fn from_path(path: PathBuf) -> Self {
        #[cfg(windows)]
        {
            let name = path.to_string_lossy().into_owned();
            // Accept either a bare pipe name or the canonical \\.\pipe\ form.
            if name.starts_with(r"\\.\pipe\") {
                Endpoint::Pipe(name)
            } else {
                Endpoint::Pipe(format!(r"\\.\pipe\{name}"))
            }
        }
        #[cfg(unix)]
        {
            Endpoint::Unix(path)
        }
    }

    pub async fn connect(&self) -> io::Result<BoxStream> {
        #[cfg(unix)]
        {
            let Endpoint::Unix(path) = self;
            let s = tokio::net::UnixStream::connect(path).await?;
            Ok(Box::new(s))
        }
        #[cfg(windows)]
        {
            use std::time::Duration;
            let Endpoint::Pipe(name) = self;
            // The daemon only has a pipe instance listening for a moment before
            // each client arrives; a connect landing in the gap between "old
            // instance handed off" and "new instance listening" fails with
            // ERROR_PIPE_BUSY (231). Retry briefly, as recommended by the tokio
            // named-pipe docs. This is the canonical client-side win.
            let mut last_err: Option<std::io::Error> = None;
            for _ in 0..100 {
                match tokio::net::windows::named_pipe::ClientOptions::new().open(name) {
                    Ok(c) => return Ok(Box::new(c)),
                    Err(e) if e.raw_os_error() == Some(231) => {
                        last_err = Some(e);
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(e) => return Err(e),
                }
            }
            Err(last_err.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "named pipe connect retried too many times")
            }))
        }
    }

    /// Bind the listening end. On Unix a stale socket file (daemon crashed) is
    /// removed, but a *live* one yields `AddrInUse` so a second daemon refuses
    /// to start.
    pub async fn bind(&self) -> io::Result<Listener> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let Endpoint::Unix(path) = self;
            if let Some(parent) = path.parent() {
                paths::ensure_dir(parent)?;
            }
            if path.exists() {
                match tokio::net::UnixStream::connect(path).await {
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AddrInUse,
                            format!("another Tide daemon is listening on {}", path.display()),
                        ))
                    }
                    Err(_) => {
                        let _ = std::fs::remove_file(path);
                    }
                }
            }
            let listener = tokio::net::UnixListener::bind(path)?;
            // Only the owning user may talk to the daemon.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            Ok(Listener::Unix(listener))
        }
        #[cfg(windows)]
        {
            let Endpoint::Pipe(name) = self;
            let first = tokio::net::windows::named_pipe::ServerOptions::new()
                .first_pipe_instance(true)
                .create(name)?;
            // Channel capacity beyond the number of hot instances: connected
            // servers queue here until the accept loop drains them, so a burst
            // never blocks a refill chain from reaching its next ConnectNamedPipe.
            let (tx, rx) = tokio::sync::mpsc::channel(PIPE_HOT_INSTANCES * 2);
            // Keep pipe instances permanently waiting in ConnectNamedPipe so a
            // client can never observe a missing listener (ERROR_PIPE_BUSY).
            // See `spawn_pipe_refill` for the design.
            spawn_pipe_refill(name.clone(), tx, Some(first));
            Ok(Listener::Windows {
                ready: tokio::sync::Mutex::new(rx),
            })
        }
    }
}

/// How many named-pipe instances are kept permanently waiting in
/// ConnectNamedPipe. `ClientOptions::open` is a synchronous system call, so a
/// burst of clients issued back-to-back with no scheduling opportunity for the
/// refill tasks must be absorbed entirely by already-listening instances. The
/// real daemon workload (CLI / GUI / web-host commands racing) stays far below
/// this; the client-side ERROR_PIPE_BUSY retry covers anything beyond.
#[cfg(windows)]
const PIPE_HOT_INSTANCES: usize = 8;

/// Windows only: runs `PIPE_HOT_INSTANCES` independent "refill chains" for a
/// named pipe. Each chain keeps one instance permanently waiting in
/// ConnectNamedPipe, handing a connected instance to the accept channel and
/// immediately creating + listening on a replacement. With several chains, a
/// burst of back-to-back clients is absorbed by the other chains while one is
/// between "client connected" and "replacement listening", so no client
/// observes every instance busy at once. Clients additionally retry on
/// ERROR_PIPE_BUSY (see `Endpoint::connect`), which makes the transport
/// correct even under an extreme burst.
#[cfg(windows)]
fn spawn_pipe_refill(
    name: String,
    tx: tokio::sync::mpsc::Sender<tokio::net::windows::named_pipe::NamedPipeServer>,
    first: Option<tokio::net::windows::named_pipe::NamedPipeServer>,
) {
    tokio::spawn(pipe_refill_chain(name.clone(), tx.clone(), first));
    for _ in 1..PIPE_HOT_INSTANCES {
        tokio::spawn(pipe_refill_chain(name.clone(), tx.clone(), None));
    }
}

#[cfg(windows)]
async fn pipe_refill_chain(
    name: String,
    tx: tokio::sync::mpsc::Sender<tokio::net::windows::named_pipe::NamedPipeServer>,
    mut first: Option<tokio::net::windows::named_pipe::NamedPipeServer>,
) {
    use tokio::net::windows::named_pipe::ServerOptions;
    loop {
        let server = match first.take() {
            Some(server) => server,
            None => match ServerOptions::new().create(&name) {
                Ok(server) => server,
                Err(_) => {
                    // Transient failure (e.g. temporary instance limit while
                    // the other chain holds one); retry shortly.
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    continue;
                }
            },
        };
        match server.connect().await {
            // A client connected: hand this instance over to accept() and
            // loop around to create + listen on a fresh instance.
            Ok(()) => {
                if tx.send(server).await.is_err() {
                    return; // listener dropped (daemon shutting down)
                }
            }
            // The client vanished mid-handshake; drop and try again.
            Err(_) => {}
        }
    }
}

pub enum Listener {
    #[cfg(unix)]
    Unix(tokio::net::UnixListener),
    /// Windows: receiver of already-connected named-pipe instances produced by
    /// the refill task. `accept()` just takes one off the channel. Mutex so
    /// `accept(&self)` can receive (the daemon only holds `&Listener`).
    #[cfg(windows)]
    Windows {
        ready: tokio::sync::Mutex<
            tokio::sync::mpsc::Receiver<tokio::net::windows::named_pipe::NamedPipeServer>,
        >,
    },
}

impl Listener {
    /// Accept one connection. Callers loop; cancellation is by dropping the
    /// future (e.g. inside `tokio::select!`).
    pub async fn accept(&self) -> io::Result<BoxStream> {
        match self {
            #[cfg(unix)]
            Listener::Unix(l) => {
                let (stream, _addr) = l.accept().await?;
                Ok(Box::new(stream))
            }
            #[cfg(windows)]
            Listener::Windows { ready } => {
                // The refill task always has a fresh instance waiting in
                // ConnectNamedPipe, so a client never observes ERROR_PIPE_BUSY.
                // When every client disconnects we still wait for the next one;
                // the channel only closes when `bind`'s tx is dropped (daemon
                // shutdown).
                let mut ready = ready.lock().await;
                let server = ready.recv().await.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "pipe listener closed")
                })?;
                Ok(Box::new(server))
            }
        }
    }
}
