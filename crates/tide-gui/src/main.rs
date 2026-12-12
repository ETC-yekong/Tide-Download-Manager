//! Tide desktop UI.
//!
//! Cross-platform via Slint's winit backend with the software renderer: on
//! Linux the Wayland-only backend is used (no Qt/X11/GL dependency); on Windows
//! and macOS the generic winit backend (Win32 / Cocoa) is selected instead.
//! See `crates/tide-gui/Cargo.toml`.
//!
//! Layout of the program:
//! * the Slint event loop runs on the main thread (`main`);
//! * one background thread (`worker`) owns a tokio runtime and the IPC client;
//! * snapshots cross the boundary through `slint::invoke_from_event_loop`;
//! * commands cross back through a bounded mpsc channel with `try_send`.
//!
//! The failure-details clipboard is written by a tiny platform helper: `wl-copy`
//! on Linux/Wayland and `clip.exe` on Windows (macOS uses `pbcopy`). The chosen
//! tool is compiled in per target, so no external crate is needed.

mod model;
mod worker;

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, ModelRc, VecModel};

slint::include_modules!();

fn main() {
    if let Some(exit_code) = cli() {
        std::process::exit(exit_code);
    }

    let ui = match AppWindow::new() {
        Ok(ui) => ui,
        Err(err) => {
            eprintln!("tide-gui: 无法创建窗口（请检查图形会话/显示环境）：{err}");
            std::process::exit(1);
        }
    };

    let jobs_model = Rc::new(VecModel::<JobRow>::default());
    ui.set_jobs(ModelRc::from(jobs_model));

    // Restore the theme mode before the event loop runs, so the first frame
    // already reflects the saved choice (0 = follow system).
    ui.set_theme_mode(load_theme_mode());
    ui.set_accent_idx(load_accent_idx());

    let (tx, rx) = tokio::sync::mpsc::channel::<worker::Command>(64);
    let shutdown = Arc::new(tokio::sync::Notify::new());

    // Poll the system color scheme once a second while the event loop runs, so
    // "follow system" mode tracks preference changes made during the session.
    // The winit backend (via the XDG desktop-portal watcher on Linux) keeps
    // SlintContext's color scheme in sync with the system; this timer only
    // mirrors that value into the UI's `system-dark` property, which drives
    // the hand-drawn palette.
    let _system_dark_timer = {
        let weak = ui.as_weak();
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
            if let Some(ui) = weak.upgrade() {
                apply_system_dark(&ui);
            }
        });
        timer
    };

    let weak = ui.as_weak();
    let push = move |snapshot: worker::Snapshot| {
        let weak = weak.clone();
        // If the event loop is gone the result is an error; dropping the
        // snapshot is the right thing to do then.
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                apply_snapshot(&ui, snapshot);
            }
        });
    };

    let ipc_thread = match worker::spawn(rx, push, shutdown.clone()) {
        Ok(handle) => Some(handle),
        Err(err) => {
            ui.set_notice(format!("无法启动后台线程：{err}").into());
            ui.set_notice_error(true);
            None
        }
    };

    wire_callbacks(&ui, &tx);

    let run_result = ui.run();

    // Stop the IPC thread: one notify for the select!/backoff loops and one
    // channel message for a loop parked in `recv()`.
    shutdown.notify_one();
    let _ = tx.try_send(worker::Command::Shutdown);
    drop(tx);
    if let Some(handle) = ipc_thread {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if handle.is_finished() {
            let _ = handle.join();
        } else {
            eprintln!("tide-gui: 后台 IPC 线程未能在 3 秒内退出");
        }
    }

    if let Err(err) = run_result {
        eprintln!("tide-gui: 事件循环错误：{err}");
        std::process::exit(1);
    }
}

fn wire_callbacks(ui: &AppWindow, tx: &tokio::sync::mpsc::Sender<worker::Command>) {
    let add_tx = tx.clone();
    ui.on_add_requested(move |url| {
        let _ = add_tx.try_send(worker::Command::Add(url.to_string()));
    });

    let pause_tx = tx.clone();
    ui.on_pause_requested(move |id| {
        let _ = pause_tx.try_send(worker::Command::Pause(id.to_string()));
    });

    let resume_tx = tx.clone();
    ui.on_resume_requested(move |id| {
        let _ = resume_tx.try_send(worker::Command::Resume(id.to_string()));
    });

    let retry_tx = tx.clone();
    ui.on_retry_requested(move |id| {
        let _ = retry_tx.try_send(worker::Command::Retry(id.to_string()));
    });

    let cancel_tx = tx.clone();
    ui.on_cancel_requested(move |id| {
        let _ = cancel_tx.try_send(worker::Command::Cancel(id.to_string()));
    });

    let remove_tx = tx.clone();
    ui.on_remove_requested(move |id, delete_files| {
        let _ = remove_tx.try_send(worker::Command::Remove {
            id: id.to_string(),
            delete_files,
        });
    });

    let reconnect_tx = tx.clone();
    ui.on_retry_connect_requested(move || {
        let _ = reconnect_tx.try_send(worker::Command::Reconnect);
    });

    let open_tx = tx.clone();
    ui.on_open_dir_requested(move || {
        let _ = open_tx.try_send(worker::Command::OpenDownloadDir);
    });

    let connections_tx = tx.clone();
    ui.on_connections_changed(move |value| {
        let _ = connections_tx.try_send(worker::Command::SetConnections(value.clamp(1, 32) as u32));
    });

    let max_jobs_tx = tx.clone();
    ui.on_max_jobs_changed(move |value| {
        let _ = max_jobs_tx.try_send(worker::Command::SetMaxJobs(value.clamp(1, 16) as u32));
    });

    let speed_tx = tx.clone();
    ui.on_speed_limit_changed(move |text| {
        let _ = speed_tx.try_send(worker::Command::SetSpeedLimit(text.to_string()));
    });

    let copy_tx = tx.clone();
    ui.on_copy_error_requested(move |text| {
        let _ = copy_tx.try_send(worker::Command::CopyText(text.to_string()));
    });

    let open_file_tx = tx.clone();
    ui.on_open_file_requested(move |dest| {
        let _ = open_file_tx.try_send(worker::Command::OpenFile(dest.to_string()));
    });

    let open_location_tx = tx.clone();
    ui.on_open_location_requested(move |dir| {
        let _ = open_location_tx.try_send(worker::Command::OpenLocation(dir.to_string()));
    });

    let download_dir_tx = tx.clone();
    ui.on_download_dir_changed(move |dir| {
        let _ = download_dir_tx.try_send(worker::Command::SetDownloadDir(dir.to_string()));
    });

    let auto_resume_tx = tx.clone();
    ui.on_auto_resume_changed(move |value| {
        let _ = auto_resume_tx.try_send(worker::Command::SetAutoResume(value));
    });

    let notify_tx = tx.clone();
    ui.on_notify_changed(move |value| {
        let _ = notify_tx.try_send(worker::Command::SetNotifyOnComplete(value));
    });

    let categorize_tx = tx.clone();
    ui.on_categorize_changed(move |value| {
        let _ = categorize_tx.try_send(worker::Command::SetCategorizeByType(value));
    });

    // Theme mode is a GUI-local preference: applying it is done by the Slint
    // bindings already (root.theme-mode assignment); here we only persist it.
    ui.on_theme_changed(move |mode| {
        let _ = save_theme_mode(mode);
    });

    // Accent colour is a GUI-local preference too; persisted in gui.json.
    ui.on_accent_changed(move |idx| {
        let _ = save_accent_idx(idx);
    });
}

/// GUI-local preferences live in `$XDG_CONFIG_HOME/tide/gui.json` — separate
/// from the daemon's `settings.json` so that changing the GUI theme never
/// touches download settings and vice versa.
fn gui_config_path() -> std::path::PathBuf {
    tide_ipc::paths::config_dir().join("tide").join("gui.json")
}

fn load_theme_mode() -> i32 {
    let raw = match std::fs::read_to_string(gui_config_path()) {
        Ok(raw) => raw,
        Err(_) => return 0, // follow system
    };
    serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .and_then(|value| value.get("theme_mode").and_then(|v| v.as_i64()))
        .map(|mode| mode.clamp(0, 2) as i32)
        .unwrap_or(0)
}

fn load_accent_idx() -> i32 {
    let raw = match std::fs::read_to_string(gui_config_path()) {
        Ok(raw) => raw,
        Err(_) => return 0, // blue
    };
    serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .and_then(|value| value.get("accent_idx").and_then(|v| v.as_i64()))
        .map(|idx| idx.clamp(0, 7) as i32)
        .unwrap_or(0)
}

fn save_theme_mode(mode: i32) -> Result<(), String> {
    write_gui_config(&serde_json::json!({ "theme_mode": mode.clamp(0, 2) }))
}

fn save_accent_idx(idx: i32) -> Result<(), String> {
    write_gui_config(&serde_json::json!({ "accent_idx": idx.clamp(0, 7) }))
}

/// Merge a partial patch into `gui.json`, preserving unrelated keys (so saving
/// the theme mode does not clobber the accent colour and vice versa).
fn write_gui_config(patch: &serde_json::Value) -> Result<(), String> {
    let path = gui_config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("无法创建配置目录：{err}"))?;
    }
    let mut current: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if let (Some(dst), Some(src)) = (current.as_object_mut(), patch.as_object()) {
        for (key, value) in src {
            dst.insert(key.clone(), value.clone());
        }
    }
    std::fs::write(&path, serde_json::to_string_pretty(&current).unwrap_or_default())
        .map_err(|err| format!("无法写入主题设置：{err}"))?;
    Ok(())
}

/// Mirror the effective system color scheme into the UI's `system-dark`
/// property. Only meaningful in "follow system" mode (theme-mode 0); the Slint
/// binding `theme-dark` combines the two, so the timer may only update
/// `system-dark` and the palette reacts automatically.
///
/// `color_scheme(None)` returns the process-wide scheme set by the platform:
/// on Linux the winit backend receives updates through the
/// XDG desktop-portal color-scheme setting.
fn apply_system_dark(ui: &AppWindow) {
    use slint::private_unstable_api::re_exports::{ColorScheme, WindowInner};
    let dark = {
        let window = ui.window();
        let inner = WindowInner::from_pub(window);
        inner.context().color_scheme(None) == ColorScheme::Dark
    };
    ui.set_system_dark(dark);
}

/// "0.4.0-dev" -> "v0.4.0 (dev)"; anything else keeps the `v` prefix and the
/// raw semver string.
fn display_version(version: &str) -> String {
    if let Some(base) = version.strip_suffix("-dev") {
        format!("v{base} (dev)")
    } else {
        format!("v{version}")
    }
}

/// Map a connection count to its index in the preset list (4, 8, …, 32).
fn connection_preset_index(connections: u32) -> i32 {
    let presets = tide_ipc::CONNECTION_PRESETS;
    match presets.iter().position(|&p| p == connections) {
        Some(index) => index as i32,
        None => 1, // default to 8
    }
}

fn apply_snapshot(ui: &AppWindow, snapshot: worker::Snapshot) {
    ui.set_phase(snapshot.phase as i32);
    ui.set_version_text(
        snapshot
            .version
            .as_deref()
            .map(display_version)
            .unwrap_or_default()
            .into(),
    );
    ui.set_speed_text(format!("↓ {}", model::format_speed(snapshot.speed_bps)).into());
    ui.set_active_text(
        format!("活动 {} / 共 {}", snapshot.active_jobs, snapshot.total_jobs).into(),
    );

    let rows: Vec<JobRow> = snapshot.jobs.iter().map(model::job_row).collect();
    apply_rows(ui, rows);

    if let Some(settings) = snapshot.settings {
        let conn = settings.max_connections.clamp(
            tide_ipc::CONNECTIONS_MIN,
            tide_ipc::CONNECTIONS_MAX,
        );
        ui.set_connections(conn as i32);
        ui.set_connection_preset_index(connection_preset_index(conn));
        ui.set_max_jobs(settings.max_concurrent_jobs.min(16) as i32);
        ui.set_speed_limit_text((settings.speed_limit_bps / 1024).to_string().into());
        ui.set_download_dir(settings.download_dir.into());
        ui.set_categorize_by_type(settings.categorize_by_type);
    }

    if let Some((message, is_error)) = snapshot.notice {
        ui.set_notice(message.into());
        ui.set_notice_error(is_error);
    }
}

/// Update the existing model row-by-row when the job ids line up, so a progress
/// tick does not reset the scroll position or rebuild hover state. Only a
/// structural change (add/remove) replaces the whole vector.
fn apply_rows(ui: &AppWindow, rows: Vec<JobRow>) {
    let model = ui.get_jobs();
    let Some(vec_model) = model.as_any().downcast_ref::<VecModel<JobRow>>() else {
        ui.set_jobs(ModelRc::from(Rc::new(VecModel::from(rows))));
        return;
    };

    let same_ids = vec_model.row_count() == rows.len()
        && rows.iter().enumerate().all(|(index, row)| {
            vec_model
                .row_data(index)
                .is_some_and(|current| current.id == row.id)
        });

    if same_ids {
        for (index, row) in rows.into_iter().enumerate() {
            vec_model.set_row_data(index, row);
        }
    } else {
        vec_model.set_vec(rows);
    }
}

fn cli() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return None;
    }
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print_help();
        return Some(0);
    }
    if args.iter().any(|arg| arg == "-V" || arg == "--version") {
        println!("tide-gui {}", display_version(env!("CARGO_PKG_VERSION")));
        return Some(0);
    }
    if let Some(unknown) = args.first() {
        eprintln!("tide-gui: 未知参数 `{unknown}`");
        eprintln!("使用 `tide-gui --help` 查看用法。");
    }
    Some(2)
}

fn print_help() {
    println!("Tide Download Manager — Wayland 原生桌面界面");
    println!();
    println!("用法: tide-gui [选项]");
    println!();
    println!("选项:");
    println!("  -h, --help     显示此帮助并退出");
    println!("  -V, --version  显示版本并退出");
    println!();
    println!("环境变量:");
    println!("  TIDE_SOCKET        覆盖 daemon 的 socket 路径");
    println!("  TIDE_DAEMON        覆盖 tided 可执行文件路径");
    println!("  TIDE_DOWNLOAD_DIR  覆盖默认下载目录");
}
