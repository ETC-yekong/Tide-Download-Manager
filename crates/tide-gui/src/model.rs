//! Pure formatting helpers that turn the daemon's `JobView` into the strings
//! the UI binds to. Keeping this out of the Slint file means the .slint stays a
//! layout description and all locale/format decisions live in one place.

use tide_ipc::{JobStatus, JobView};

/// 0 queued, 1 connecting, 2 downloading, 3 paused, 4 completed, 5 failed, 6 cancelled.
/// The Slint file compares this integer to pick colours.
fn status_kind(status: JobStatus) -> i32 {
    match status {
        JobStatus::Queued => 0,
        JobStatus::Connecting => 1,
        JobStatus::Downloading => 2,
        JobStatus::Paused => 3,
        JobStatus::Completed => 4,
        JobStatus::Failed => 5,
        JobStatus::Cancelled => 6,
    }
}

fn status_text(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Queued => "等待中",
        JobStatus::Connecting => "连接中",
        JobStatus::Downloading => "下载中",
        JobStatus::Paused => "已暂停",
        JobStatus::Completed => "已完成",
        JobStatus::Failed => "失败",
        JobStatus::Cancelled => "已取消",
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

pub fn format_speed(bytes_per_sec: u64) -> String {
    format!("{}/s", format_bytes(bytes_per_sec))
}

fn format_eta(secs: u64) -> String {
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    let seconds = secs % 60;
    if hours > 0 {
        format!("剩余 {hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("剩余 {minutes:02}:{seconds:02}")
    }
}

fn percent_text(job: &JobView) -> String {
    if job.total_bytes == 0 {
        return "--".to_string();
    }
    let percent = job.progress() * 100.0;
    if percent >= 99.95 {
        "100%".to_string()
    } else {
        format!("{percent:.1}%")
    }
}

fn size_text(job: &JobView) -> String {
    if job.total_bytes == 0 {
        format!("{} / 未知大小", format_bytes(job.downloaded_bytes))
    } else {
        format!(
            "{} / {}",
            format_bytes(job.downloaded_bytes),
            format_bytes(job.total_bytes)
        )
    }
}

fn eta_text(job: &JobView) -> String {
    if !matches!(
        job.status,
        JobStatus::Queued | JobStatus::Connecting | JobStatus::Downloading
    ) {
        return String::new();
    }
    if job.eta_secs == 0 {
        "剩余 --".to_string()
    } else {
        format_eta(job.eta_secs)
    }
}

fn connections_text(job: &JobView) -> String {
    if job.connections == 0 {
        String::new()
    } else if job.active_connections > 0 && job.active_connections != job.connections {
        format!("{}/{} 连接", job.active_connections, job.connections)
    } else {
        format!("{} 连接", job.connections)
    }
}

/// Text put on the clipboard by "复制失败信息": everything needed to report a
/// broken download without asking the user to re-type it.
fn failure_report(job: &JobView) -> String {
    let total = if job.total_bytes == 0 {
        "未知".to_string()
    } else {
        format_bytes(job.total_bytes)
    };
    format!(
        "任务：{}\nURL：{}\n保存到：{}\n状态：{}\n进度：{} / {}\n错误：{}",
        job.filename,
        job.url,
        job.dest,
        status_text(job.status),
        format_bytes(job.downloaded_bytes),
        total,
        job.error.as_deref().unwrap_or("（daemon 未提供错误信息）"),
    )
}

/// Build one row of the list. Called on the Slint thread from `apply_snapshot`.
pub fn job_row(job: &JobView) -> crate::JobRow {
    let failed = job.status == JobStatus::Failed;
    let error_text = job
        .error
        .as_deref()
        .map(|error| format!("错误：{error}"))
        .unwrap_or_else(|| "错误：未知".to_string());

    crate::JobRow {
        id: job.id.clone().into(),
        filename: job.filename.clone().into(),
        dir: job.dir.clone().into(),
        dest: job.dest.clone().into(),
        status_kind: status_kind(job.status),
        status_text: status_text(job.status).into(),
        progress: job.progress(),
        percent_text: percent_text(job).into(),
        size_text: size_text(job).into(),
        speed_text: if job.status.is_active() {
            format_speed(job.speed_bps).into()
        } else {
            "".into()
        },
        eta_text: eta_text(job).into(),
        connections_text: connections_text(job).into(),
        error_text: error_text.into(),
        copy_text: if failed {
            failure_report(job).into()
        } else {
            "".into()
        },
        has_error: failed,
        can_pause: job.status.is_active(),
        can_resume: job.status == JobStatus::Paused,
        can_cancel: job.status.is_active() || job.status == JobStatus::Paused,
        can_retry: failed,
    }
}
