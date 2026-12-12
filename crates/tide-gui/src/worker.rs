//! The single background thread that owns the IPC connection.
//!
//! The Slint event loop lives on the main thread and must never block. This
//! module owns a `tokio::runtime::Runtime` and a `tide_ipc::Client`, polls the
//! daemon every 700 ms while connected, reconnects with exponential backoff
//! when it is not, and pushes immutable snapshots to the UI through
//! `slint::invoke_from_event_loop` (wired up in `main.rs`).
//!
//! UI -> worker traffic is a bounded `tokio::sync::mpsc` channel; the UI uses
//! `try_send` only, so a slow or wedged daemon can never block a click.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tide_ipc::{spawn, AddParams, Client, JobView, Settings};
use tokio::sync::mpsc::Receiver;
use tokio::sync::Notify;
use tokio::time::{interval, timeout, MissedTickBehavior};

const POLL_INTERVAL: Duration = Duration::from_millis(700);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const RECONNECT_MAX: Duration = Duration::from_secs(5);

pub enum Command {
    Add(String),
    Pause(String),
    Resume(String),
    Retry(String),
    Cancel(String),
    Remove { id: String, delete_files: bool },
    Reconnect,
    SetConnections(u32),
    SetMaxJobs(u32),
    SetSpeedLimit(String),
    SetDownloadDir(String),
    SetAutoResume(bool),
    SetNotifyOnComplete(bool),
    SetCategorizeByType(bool),
    OpenDownloadDir,
    OpenFile(String),
    OpenLocation(String),
    CopyText(String),
    Shutdown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Connecting = 0,
    Online = 1,
    Offline = 2,
}

/// Everything the UI needs for one redraw. Plain data, so it is `Send` and can
/// cross the thread boundary; the Slint types are only touched on the UI thread.
pub struct Snapshot {
    pub phase: Phase,
    pub version: Option<String>,
    pub speed_bps: u64,
    pub active_jobs: u32,
    pub total_jobs: u32,
    pub jobs: Vec<JobView>,
    pub settings: Option<Settings>,
    pub notice: Option<(String, bool)>,
}

pub fn spawn(
    rx: Receiver<Command>,
    push: impl Fn(Snapshot) + Send + 'static,
    shutdown: Arc<Notify>,
) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("tide-gui-ipc".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("tide-gui-rt")
                .enable_all()
                .build();
            match runtime {
                Ok(runtime) => runtime.block_on(run(rx, push, shutdown)),
                Err(err) => push(Snapshot {
                    phase: Phase::Offline,
                    version: None,
                    speed_bps: 0,
                    active_jobs: 0,
                    total_jobs: 0,
                    jobs: Vec::new(),
                    settings: None,
                    notice: Some((format!("后台运行时启动失败：{err}"), true)),
                }),
            }
        })
}

struct SessionState {
    version: Option<String>,
    settings: Option<Settings>,
    settings_dirty: bool,
    notice: Option<(String, bool)>,
    speed_bps: u64,
    active_jobs: u32,
    total_jobs: u32,
    jobs: Vec<JobView>,
}

impl SessionState {
    fn new() -> Self {
        Self {
            version: None,
            settings: None,
            settings_dirty: false,
            notice: None,
            speed_bps: 0,
            active_jobs: 0,
            total_jobs: 0,
            jobs: Vec::new(),
        }
    }

    fn notify(&mut self, message: impl Into<String>, is_error: bool) {
        self.notice = Some((message.into(), is_error));
    }

    fn emit(&mut self, push: &impl Fn(Snapshot)) {
        let settings = if self.settings_dirty {
            self.settings_dirty = false;
            self.settings.clone()
        } else {
            None
        };
        push(Snapshot {
            phase: Phase::Online,
            version: self.version.clone(),
            speed_bps: self.speed_bps,
            active_jobs: self.active_jobs,
            total_jobs: self.total_jobs,
            jobs: self.jobs.clone(),
            settings,
            notice: self.notice.take(),
        });
    }
}

enum Ended {
    Shutdown,
    Disconnected(String),
}

async fn run(mut rx: Receiver<Command>, push: impl Fn(Snapshot), shutdown: Arc<Notify>) {
    let mut backoff = Duration::from_millis(250);
    let mut announce_connecting = true;
    // `ensure_daemon` is only invoked on the first failure of a session and when
    // the user explicitly asks to retry; we never spawn a daemon behind their back
    // over and over.
    let mut auto_started = false;
    let mut force_ensure = true;
    let mut start_error_reported = false;

    loop {
        if announce_connecting {
            announce_connecting = false;
            push(Snapshot {
                phase: Phase::Connecting,
                version: None,
                speed_bps: 0,
                active_jobs: 0,
                total_jobs: 0,
                jobs: Vec::new(),
                settings: None,
                notice: None,
            });
        }

        let connect = tokio::select! {
            biased;
            _ = shutdown.notified() => return,
            result = Client::connect() => result,
        };

        match connect {
            Ok(mut client) => {
                backoff = Duration::from_millis(250);
                start_error_reported = false;
                match session(&mut client, &mut rx, &push, &shutdown).await {
                    Ended::Shutdown => return,
                    Ended::Disconnected(reason) => {
                        push_offline(
                            &push,
                            format!("与 daemon 的连接已断开：{reason}，正在重连…"),
                        );
                    }
                }
            }
            Err(err) => {
                if force_ensure || !auto_started {
                    force_ensure = false;
                    auto_started = true;
                    let ensured = tokio::select! {
                        biased;
                        _ = shutdown.notified() => return,
                        result = spawn::ensure_daemon(Duration::from_secs(5)) => result,
                    };
                    match ensured {
                        Ok(()) => {
                            announce_connecting = true;
                            continue;
                        }
                        Err(ensure_err) => {
                            if !start_error_reported {
                                start_error_reported = true;
                                let message = if ensure_err.code == "daemon_missing" {
                                    "找不到 tided：请先构建或安装 daemon".to_string()
                                } else {
                                    format!("无法启动 daemon：{}", ensure_err.message)
                                };
                                push_offline(&push, message);
                            }
                        }
                    }
                } else {
                    push_offline(&push, format!("daemon 未运行（{}）", err.message));
                }

                // Back off, but keep handling the few actions that still make
                // sense offline (retry, open the download folder, copy).
                let sleep = tokio::time::sleep(backoff);
                tokio::pin!(sleep);
                loop {
                    tokio::select! {
                        biased;
                        _ = shutdown.notified() => return,
                        _ = &mut sleep => break,
                        command = rx.recv() => match command {
                            None | Some(Command::Shutdown) => return,
                            Some(Command::Reconnect) => {
                                backoff = Duration::from_millis(250);
                                force_ensure = true;
                                announce_connecting = true;
                                break;
                            }
                            Some(Command::OpenDownloadDir) => {
                                if let Err(err) = open_download_dir(None) {
                                    push_offline(&push, format!("打开下载目录失败：{err}"));
                                }
                            }
                            Some(Command::OpenFile(dest)) => {
                                if dest.trim().is_empty() {
                                    push_offline(&push, "文件路径为空，无法打开".to_string());
                                } else if let Err(err) = spawn::open_path(std::path::Path::new(&dest)) {
                                    push_offline(&push, format!("打开文件失败：{err}"));
                                }
                            }
                            Some(Command::OpenLocation(dir)) => {
                                if dir.trim().is_empty() {
                                    push_offline(&push, "目录为空，无法打开".to_string());
                                } else if let Err(err) =
                                    spawn::open_path(std::path::Path::new(&dir))
                                {
                                    push_offline(&push, format!("打开位置失败：{err}"));
                                }
                            }
                            Some(Command::CopyText(text)) => {
                                if let Err(err) = copy_to_clipboard(&text).await {
                                    push_offline(&push, format!("复制失败：{err}"));
                                }
                            }
                            Some(Command::Add(_)) => {
                                push_offline(&push, "daemon 未运行，暂时无法添加任务".to_string());
                            }
                            Some(_) => {
                                push_offline(&push, "daemon 未运行，无法执行该操作".to_string());
                            }
                        }
                    }
                }
                backoff = (backoff * 2).min(RECONNECT_MAX);
            }
        }
    }
}

async fn session(
    client: &mut Client,
    rx: &mut Receiver<Command>,
    push: &impl Fn(Snapshot),
    shutdown: &Notify,
) -> Ended {
    let mut state = SessionState::new();

    let ping = match timeout(REQUEST_TIMEOUT, client.ping()).await {
        Ok(Ok(ping)) => ping,
        Ok(Err(err)) => return Ended::Disconnected(err.message),
        Err(_) => return Ended::Disconnected("daemon 没有响应 ping".to_string()),
    };
    state.version = Some(ping.version);
    // A successful (re)connect replaces any "daemon 未运行" banner left over
    // from the previous session; a real error below overrides this again.
    state.notice = Some((String::new(), false));

    match timeout(REQUEST_TIMEOUT, client.settings()).await {
        Ok(Ok(settings)) => {
            state.settings = Some(settings);
            state.settings_dirty = true;
        }
        Ok(Err(err)) => state.notify(format!("读取设置失败：{}", err.message), true),
        Err(_) => state.notify("读取设置超时", true),
    }

    if let Err(reason) = refresh(client, &mut state, push).await {
        return Ended::Disconnected(reason);
    }

    let mut tick = interval(POLL_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // `interval` fires immediately; the refresh above already covered that tick.
    tick.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = shutdown.notified() => return Ended::Shutdown,
            _ = tick.tick() => {
                if let Err(reason) = refresh(client, &mut state, push).await {
                    return Ended::Disconnected(reason);
                }
            }
            command = rx.recv() => {
                match command {
                    None | Some(Command::Shutdown) => return Ended::Shutdown,
                    Some(command) => {
                        handle_command(client, command, &mut state).await;
                        // Commands are rare; the extra round-trip makes the UI
                        // respond immediately instead of on the next 700 ms tick.
                        if let Err(reason) = refresh(client, &mut state, push).await {
                            return Ended::Disconnected(reason);
                        }
                    }
                }
            }
        }
    }
}

async fn refresh(
    client: &mut Client,
    state: &mut SessionState,
    push: &impl Fn(Snapshot),
) -> Result<(), String> {
    let fetched = timeout(REQUEST_TIMEOUT, async {
        let jobs = client.list().await.map_err(|err| err.message)?;
        let stats = client.stats().await.map_err(|err| err.message)?;
        Ok::<_, String>((jobs, stats))
    })
    .await;

    let (jobs, stats) = match fetched {
        Ok(Ok(value)) => value,
        Ok(Err(message)) => return Err(message),
        Err(_) => return Err("daemon 响应超时".to_string()),
    };

    state.jobs = jobs;
    state.speed_bps = stats.speed_bps;
    state.active_jobs = stats.active_jobs;
    state.total_jobs = stats.total_jobs;
    state.emit(push);
    Ok(())
}

async fn handle_command(client: &mut Client, command: Command, state: &mut SessionState) {
    match command {
        Command::Add(url) => {
            let url = url.trim().to_string();
            if url.is_empty() {
                return;
            }
            let lower = url.to_ascii_lowercase();
            if !(lower.starts_with("http://") || lower.starts_with("https://")) {
                state.notify("请输入以 http:// 或 https:// 开头的链接", true);
                return;
            }
            let params = AddParams {
                url,
                ..AddParams::default()
            };
            match client.add(&params).await {
                Ok(job) => state.notify(format!("已添加：{}", job.filename), false),
                Err(err) => state.notify(format!("添加失败：{}", err.message), true),
            }
        }
        Command::Pause(id) => match client.pause(&id).await {
            Ok(_) => {}
            Err(err) => state.notify(format!("暂停失败：{}", err.message), true),
        },
        Command::Resume(id) => match client.resume(&id).await {
            Ok(_) => {}
            Err(err) => state.notify(format!("继续失败：{}", err.message), true),
        },
        Command::Retry(id) => match client.retry(&id).await {
            Ok(_) => {}
            Err(err) => state.notify(format!("重试失败：{}", err.message), true),
        },
        Command::Cancel(id) => match client.cancel(&id).await {
            Ok(_) => state.notify("已取消任务", false),
            Err(err) => state.notify(format!("取消失败：{}", err.message), true),
        },
        Command::Remove { id, delete_files } => match client.remove(&id, delete_files).await {
            Ok(()) => state.notify(
                if delete_files {
                    "已删除任务和文件"
                } else {
                    "已删除任务（文件已保留）"
                },
                false,
            ),
            Err(err) => state.notify(format!("删除失败：{}", err.message), true),
        },
        Command::SetConnections(value) => {
            let value = value.clamp(1, 32);
            apply_settings(client, state, json!({ "max_connections": value }), "连接数").await;
        }
        Command::SetMaxJobs(value) => {
            let value = value.clamp(1, 16);
            apply_settings(
                client,
                state,
                json!({ "max_concurrent_jobs": value }),
                "并发任务数",
            )
            .await;
        }
        Command::SetSpeedLimit(text) => match parse_kbps(&text) {
            Some(kbps) => {
                let bps = kbps.saturating_mul(1024);
                apply_settings(client, state, json!({ "speed_limit_bps": bps }), "限速").await;
            }
            None => {
                state.notify("限速需要是数字（KB/s，0 = 无限）", true);
                // Force the UI to be re-synced with the daemon's real value.
                state.settings_dirty = true;
            }
        },
        Command::SetDownloadDir(dir) => {
            if dir.trim().is_empty() {
                state.notify("保存位置不能为空", true);
                return;
            }
            apply_settings(
                client,
                state,
                json!({ "download_dir": dir.trim() }),
                "保存位置",
            )
            .await;
        }
        Command::SetAutoResume(value) => {
            apply_settings(
                client,
                state,
                json!({ "auto_resume": value }),
                "自动继续",
            )
            .await;
        }
        Command::SetNotifyOnComplete(value) => {
            apply_settings(
                client,
                state,
                json!({ "notify_on_complete": value }),
                "完成通知",
            )
            .await;
        }
        Command::SetCategorizeByType(value) => {
            apply_settings(
                client,
                state,
                json!({ "categorize_by_type": value }),
                "按类型分类",
            )
            .await;
        }
        Command::OpenDownloadDir => {
            let dir = state.settings.as_ref().map(|s| s.download_dir.clone());
            if let Err(err) = open_download_dir(dir) {
                state.notify(format!("打开下载目录失败：{err}"), true);
            }
        }
        Command::OpenFile(dest) => {
            if dest.trim().is_empty() {
                state.notify("文件路径为空，无法打开", true);
            } else if let Err(err) = spawn::open_path(std::path::Path::new(&dest)) {
                state.notify(format!("打开文件失败：{err}"), true);
            }
        }
        Command::OpenLocation(dir) => {
            if dir.trim().is_empty() {
                state.notify("目录为空，无法打开", true);
            } else if let Err(err) = spawn::open_path(std::path::Path::new(&dir)) {
                state.notify(format!("打开位置失败：{err}"), true);
            }
        }
        Command::CopyText(text) => match copy_to_clipboard(&text).await {
            Ok(()) => state.notify("失败信息已复制到剪贴板", false),
            Err(err) => state.notify(format!("复制失败：{err}"), true),
        },
        Command::Reconnect | Command::Shutdown => {}
    }
}

async fn apply_settings(
    client: &mut Client,
    state: &mut SessionState,
    patch: serde_json::Value,
    label: &str,
) {
    let saved = match client.set_settings(patch).await {
        Ok(saved) => saved,
        Err(err) => {
            state.notify(format!("{label}修改失败：{}", err.message), true);
            state.settings_dirty = true;
            return;
        }
    };
    // The contract is set-then-get: the daemon may clamp our value, and the UI
    // must show what was actually stored rather than what we asked for.
    match client.settings().await {
        Ok(fresh) => {
            state.settings = Some(fresh);
            state.settings_dirty = true;
        }
        Err(err) => {
            state.settings = Some(saved);
            state.settings_dirty = true;
            state.notify(
                format!("{label}已保存，但读取设置失败：{}", err.message),
                true,
            );
        }
    }
}

fn parse_kbps(text: &str) -> Option<u64> {
    let text = text.trim();
    if text.is_empty() {
        return Some(0);
    }
    text.parse::<u64>().ok()
}

fn open_download_dir(configured: Option<String>) -> io::Result<()> {
    let dir = configured
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(tide_ipc::paths::download_dir);
    spawn::open_path(&dir)
}

/// Copy failure details to the system clipboard through a small platform
/// helper: `wl-copy` on Linux/Wayland, `clip.exe` on Windows, `pbcopy` on macOS.
/// The helper is selected at compile time per target.
async fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let owned = text.to_string();
    let joined = tokio::task::spawn_blocking(move || write_clipboard(&owned))
        .await
        .map_err(|err| format!("复制任务失败：{err}"))?;
    joined
}

#[cfg(target_os = "linux")]
fn clipboard_command() -> (&'static str, &'static [&'static str], &'static str) {
    ("wl-copy", &[], "wl-clipboard")
}

#[cfg(target_os = "windows")]
fn clipboard_command() -> (&'static str, &'static [&'static str], &'static str) {
    ("clip", &[], "Windows clip.exe")
}

#[cfg(target_os = "macos")]
fn clipboard_command() -> (&'static str, &'static [&'static str], &'static str) {
    ("pbcopy", &[], "macOS pbcopy")
}

fn write_clipboard(text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Command as ProcessCommand, Stdio};

    let (program, args, install_hint) = clipboard_command();
    let mut command = ProcessCommand::new(program);
    command.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            format!("找不到 {program}（请安装 {install_hint}）")
        } else {
            format!("无法启动 {program}：{err}")
        }
    })?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|err| format!("写入剪贴板失败：{err}"))?;
    }
    let status = child
        .wait()
        .map_err(|err| format!("{program} 运行失败：{err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} 退出码 {status}"))
    }
}

fn push_offline(push: &impl Fn(Snapshot), message: impl Into<String>) {
    push(Snapshot {
        phase: Phase::Offline,
        version: None,
        speed_bps: 0,
        active_jobs: 0,
        total_jobs: 0,
        jobs: Vec::new(),
        settings: None,
        notice: Some((message.into(), true)),
    });
}


