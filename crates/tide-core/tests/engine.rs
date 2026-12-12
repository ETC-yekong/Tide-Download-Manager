//! End-to-end engine tests against a real HTTP/1.1 server.
//!
//! The server deliberately throttles **per connection**, which is how most CDNs
//! and file hosts behave. That makes the multi-connection speed-up measurable
//! instead of theoretical, and exercises the same code path a user hits.
//!
//! Timing assertions are ratio-based with generous margins so they are stable on
//! a loaded CI machine.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tide_core::Manager;
use tide_ipc::{AddParams, JobStatus, JobView, Settings};

const MIB: usize = 1024 * 1024;

fn body(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

struct TestServer {
    base: String,
    stop: Arc<AtomicBool>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Serve `/file.bin` with `len` bytes at `per_conn_bps` bytes/second per
/// connection. When `ranges` is false the server ignores `Range` (like a naive
/// PHP download script), exercising the single-stream fallback.
fn start_server(len: usize, per_conn_bps: u64, ranges: bool) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = stop.clone();
    let payload = Arc::new(body(len));

    std::thread::spawn(move || loop {
        if stop_worker.load(Ordering::SeqCst) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let payload = payload.clone();
                std::thread::spawn(move || {
                    let _ = handle(stream, payload, len, per_conn_bps, ranges);
                });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(_) => break,
        }
    });

    TestServer {
        base: format!("http://{addr}/file.bin"),
        stop,
    }
}

fn parse_range(value: &str, total: u64) -> Option<(u64, u64)> {
    let spec = value.trim().strip_prefix("bytes=")?;
    let (start, end) = spec.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end = if end.trim().is_empty() {
        total - 1
    } else {
        end.trim().parse::<u64>().ok()?.min(total - 1)
    };
    (start <= end && start < total).then_some((start, end))
}

fn handle(
    mut stream: TcpStream,
    payload: Arc<Vec<u8>>,
    len: usize,
    per_conn_bps: u64,
    ranges: bool,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut range = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("range:") {
            range = parse_range(value, len as u64);
        }
    }

    let (status, start, end) = match (ranges, range) {
        (true, Some((start, end))) => ("206 Partial Content", start, end),
        _ => ("200 OK", 0, len as u64 - 1),
    };

    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Disposition: attachment; filename=\"test file.bin\"\r\nAccept-Ranges: {}\r\nConnection: close\r\n",
        end - start + 1,
        if ranges { "bytes" } else { "none" }
    );
    if status.starts_with("206") {
        head.push_str(&format!("Content-Range: bytes {start}-{end}/{len}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;

    let slice = &payload[start as usize..=end as usize];
    write_throttled(&mut stream, slice, per_conn_bps)
}

fn write_throttled(stream: &mut TcpStream, data: &[u8], bps: u64) -> std::io::Result<()> {
    if bps == 0 {
        return stream.write_all(data);
    }
    let started = Instant::now();
    let mut sent = 0usize;
    for chunk in data.chunks(16 * 1024) {
        stream.write_all(chunk)?;
        sent += chunk.len();
        let target = Duration::from_secs_f64(sent as f64 / bps as f64);
        if let Some(remaining) = target.checked_sub(started.elapsed()) {
            std::thread::sleep(remaining);
        }
    }
    Ok(())
}

fn scratch(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let dir = std::env::temp_dir().join(format!("tide-it-{name}-{}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn new_manager(dir: &Path) -> Arc<Manager> {
    let settings = Settings {
        download_dir: dir.to_string_lossy().into_owned(),
        max_connections: 8,
        max_concurrent_jobs: 4,
        min_segment_bytes: 256 * 1024,
        auto_resume: false,
        speed_limit_bps: 0,
        ..Settings::default()
    };
    Manager::load(settings, dir.to_path_buf(), dir.join("settings.json"))
        .await
        .expect("manager")
}

async fn wait_status(
    manager: &Arc<Manager>,
    id: &str,
    status: JobStatus,
    timeout: Duration,
) -> JobView {
    let deadline = Instant::now() + timeout;
    loop {
        let view = manager.get(id).await.expect("job");
        if view.status == status {
            return view;
        }
        assert!(
            Instant::now() < deadline,
            "job did not reach {status:?} in time; last state: {view:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_terminal(manager: &Arc<Manager>, id: &str, timeout: Duration) -> JobView {
    let deadline = Instant::now() + timeout;
    loop {
        let view = manager.get(id).await.expect("job");
        if view.status.is_finished() {
            return view;
        }
        assert!(
            Instant::now() < deadline,
            "job did not finish in time; last state: {view:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn assert_downloaded(view: &JobView, payload: &[u8]) {
    assert_eq!(view.status, JobStatus::Completed, "job failed: {:?}", view.error);
    let bytes = std::fs::read(&view.dest).expect("downloaded file must exist");
    assert_eq!(bytes.len(), payload.len(), "size mismatch");
    assert!(bytes == payload, "content mismatch");
    // No litter left behind.
    assert!(!Path::new(&format!("{}.tidepart", view.dest)).exists());
    assert!(!Path::new(&format!("{}.tidemeta", view.dest)).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_connections_are_far_faster_than_one() {
    let len = 8 * MIB;
    let server = start_server(len, 4 * MIB as u64, true);
    let payload = body(len);

    // --- single connection -------------------------------------------------
    let dir = scratch("single");
    let manager = new_manager(&dir).await;
    let started = Instant::now();
    let job = manager
        .add(AddParams {
            url: server.base.clone(),
            connections: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();
    let single = wait_terminal(&manager, &job.id, Duration::from_secs(30)).await;
    let single_time = started.elapsed();
    assert_downloaded(&single, &payload);

    // --- eight connections -------------------------------------------------
    let dir = scratch("multi");
    let manager = new_manager(&dir).await;
    let started = Instant::now();
    let job = manager
        .add(AddParams {
            url: server.base.clone(),
            connections: Some(8),
            ..Default::default()
        })
        .await
        .unwrap();
    let multi = wait_terminal(&manager, &job.id, Duration::from_secs(30)).await;
    let multi_time = started.elapsed();
    assert_downloaded(&multi, &payload);

    println!(
        "single: {single_time:?} ({:.2} MiB/s), eight: {multi_time:?} ({:.2} MiB/s), speed-up: {:.2}x",
        len as f64 / MIB as f64 / single_time.as_secs_f64(),
        len as f64 / MIB as f64 / multi_time.as_secs_f64(),
        single_time.as_secs_f64() / multi_time.as_secs_f64()
    );

    assert!(
        multi_time.as_secs_f64() < single_time.as_secs_f64() * 0.6,
        "eight connections were not meaningfully faster: single {single_time:?}, multi {multi_time:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_keeps_progress_and_resume_finishes_the_file() {
    let len = 6 * MIB;
    let server = start_server(len, 3 * MIB as u64, true);
    let payload = body(len);

    let dir = scratch("resume");
    let manager = new_manager(&dir).await;
    let job = manager
        .add(AddParams {
            url: server.base.clone(),
            connections: Some(4),
            ..Default::default()
        })
        .await
        .unwrap();

    // Let it get going, then pause.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let view = manager.get(&job.id).await.unwrap();
        if view.downloaded_bytes > (MIB as u64) {
            break;
        }
        assert!(Instant::now() < deadline, "download never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    manager.pause(&job.id).await.unwrap();
    let paused_at = wait_status(&manager, &job.id, JobStatus::Paused, Duration::from_secs(10)).await;
    let kept = paused_at.downloaded_bytes;
    assert!(kept > 0, "pause lost all progress");
    assert!(
        Path::new(&format!("{}.tidepart", paused_at.dest)).exists(),
        "partial file should survive a pause"
    );

    // Nothing must keep growing while paused.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let still = manager.get(&job.id).await.unwrap();
    assert_eq!(still.downloaded_bytes, kept, "bytes changed while paused");

    manager.resume(&job.id).await.unwrap();
    let resumed = manager.get(&job.id).await.unwrap();
    assert!(
        resumed.downloaded_bytes + 64 * 1024 >= kept,
        "resume restarted from zero: kept {kept}, now {}",
        resumed.downloaded_bytes
    );

    let done = wait_terminal(&manager, &job.id, Duration::from_secs(30)).await;
    assert_downloaded(&done, &payload);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_without_range_support_falls_back_to_one_stream() {
    let len = 2 * MIB;
    let server = start_server(len, 0, false);
    let payload = body(len);

    let dir = scratch("norange");
    let manager = new_manager(&dir).await;
    let job = manager
        .add(AddParams {
            url: server.base.clone(),
            connections: Some(8),
            ..Default::default()
        })
        .await
        .unwrap();

    let done = wait_terminal(&manager, &job.id, Duration::from_secs(30)).await;
    assert_downloaded(&done, &payload);
    assert!(
        done.segments.len() <= 1,
        "a non-ranged server must not be split: {:?}",
        done.segments
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn content_disposition_names_the_file() {
    let server = start_server(MIB, 0, true);
    let dir = scratch("filename");
    let manager = new_manager(&dir).await;
    let job = manager
        .add(AddParams {
            url: server.base.clone(),
            connections: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();

    let done = wait_terminal(&manager, &job.id, Duration::from_secs(30)).await;
    assert_eq!(done.status, JobStatus::Completed);
    assert_eq!(done.filename, "test file.bin");
    assert!(done.dest.ends_with("test file.bin"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_and_queue_survive_a_daemon_restart() {
    let server = start_server(2 * MIB, 2 * MIB as u64, true);
    let dir = scratch("restart");

    {
        let manager = new_manager(&dir).await;
        manager
            .add(AddParams {
                url: server.base.clone(),
                connections: Some(2),
                start: Some(false),
                ..Default::default()
            })
            .await
            .unwrap();
        manager.update_settings(serde_json::json!({"max_connections": 12})).await.unwrap();
    }

    // A fresh manager over the same directory must see the paused job and the
    // settings the daemon would have reloaded.
    let settings = tide_core::manager::load_settings(&dir.join("settings.json")).await;
    assert_eq!(settings.max_connections, 12, "settings were not persisted");
    let manager = Manager::load(settings, dir.clone(), dir.join("settings.json"))
        .await
        .unwrap();
    let jobs = manager.list().await;
    assert_eq!(jobs.len(), 1, "queue was not persisted");
    assert_eq!(jobs[0].status, JobStatus::Paused);
}
