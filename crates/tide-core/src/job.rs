//! One download job: planning, the N worker connections, work stealing, resume
//! metadata and completion.
//!
//! ## Why this is fast
//!
//! * **N parallel HTTP/1.1 connections**, so N TCP congestion windows and N
//!   server-side read paths.
//! * **Work stealing instead of a fixed split.** When a connection finishes its
//!   range it takes the upper half of the largest remaining range. The slowest
//!   connection stops growing and the total never waits on a straggler, which is
//!   what IDM calls dynamic segmentation. The number of sockets stays constant.
//! * **Positional writes (`pwrite`/`seek_write`)** into a preallocated file, so
//!   segments never contend on a file cursor and resume does not need a copy.
//! * **One request per range, streamed**, not one request per chunk: no
//!   per-chunk RTT and no per-chunk TLS handshake.
//!
//! ## Resume
//!
//! Progress is written to `<dest>.tidemeta` at most twice a second and on every
//! pause. A crash loses at most one tick of work. The partial data is
//! `<dest>.tidepart`, renamed into place on success.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch, RwLock};
use tide_ipc::{unix_now, Event, JobStatus, JobView, SegmentView, Settings};
use url::Url;

use crate::error::{io_context, Error, Result};
use crate::limiter::RateLimiter;
use crate::net::{self, Probe};
use crate::segment::{split_off, Segment, UNKNOWN_END};
use crate::util::{self, Destination};

const META_VERSION: u32 = 1;
const TICK: Duration = Duration::from_millis(500);
/// Hard ceiling on segment count. Work stealing keeps the *connection* count
/// fixed, but tiny segments would add metadata noise for no gain.
const MAX_SEGMENTS: usize = 128;

/// Everything a job needs from its owner. Cloned per attempt.
#[derive(Clone)]
pub struct Ctx {
    pub http: reqwest::Client,
    pub settings: Arc<RwLock<Settings>>,
    pub events: broadcast::Sender<Event>,
    pub limiter: Arc<RateLimiter>,
}

#[derive(Serialize, Deserialize)]
struct ResumeMeta {
    version: u32,
    url: String,
    total: u64,
    etag: Option<String>,
    updated_at: i64,
    segments: Vec<SegmentMeta>,
}

#[derive(Serialize, Deserialize)]
struct SegmentMeta {
    start: u64,
    end: u64,
    cursor: u64,
}

pub struct Job {
    pub id: String,
    pub url: Url,
    pub headers: BTreeMap<String, String>,
    /// Connections requested by the caller (already clamped by the manager).
    pub connections: u32,
    /// File-type category sub-directory ("" when categorisation is disabled).
    pub category: String,
    pub created_at: i64,
    pub explicit_name: bool,

    dest: Mutex<Destination>,
    segments: Mutex<Vec<Arc<Segment>>>,

    total: AtomicU64,
    speed: AtomicU64,
    active: AtomicU32,
    status: AtomicU8,
    error: Mutex<Option<String>>,
    completed_at: Mutex<Option<i64>>,

    stop: watch::Sender<bool>,
    pub running: AtomicBool,
    removed: AtomicBool,
    /// Set when the user cancels (as opposed to pauses) so the worker stops to
    /// `Cancelled` instead of `Paused`.
    cancelled: AtomicBool,
    /// Set when a worker proves the server ignores Range; `run` then restarts
    /// once as a single stream.
    retry_single: AtomicBool,
    force_single: AtomicBool,
    etag: Mutex<Option<String>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panicking worker must not poison job state for everyone else.
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn status_from_u8(value: u8) -> JobStatus {
    match value {
        0 => JobStatus::Queued,
        1 => JobStatus::Connecting,
        2 => JobStatus::Downloading,
        3 => JobStatus::Paused,
        4 => JobStatus::Completed,
        5 => JobStatus::Failed,
        6 => JobStatus::Cancelled,
        _ => JobStatus::Failed,
    }
}

fn status_to_u8(status: JobStatus) -> u8 {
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

impl Job {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        url: Url,
        dir: PathBuf,
        filename: String,
        explicit_name: bool,
        headers: BTreeMap<String, String>,
        connections: u32,
        category: String,
        created_at: i64,
    ) -> Arc<Self> {
        let (stop, _) = watch::channel(false);
        Arc::new(Self {
            id,
            url,
            headers,
            connections,
            category,
            created_at,
            explicit_name,
            dest: Mutex::new(Destination { dir, filename }),
            segments: Mutex::new(Vec::new()),
            total: AtomicU64::new(0),
            speed: AtomicU64::new(0),
            active: AtomicU32::new(0),
            status: AtomicU8::new(status_to_u8(JobStatus::Queued)),
            error: Mutex::new(None),
            completed_at: Mutex::new(None),
            stop,
            running: AtomicBool::new(false),
            removed: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            retry_single: AtomicBool::new(false),
            force_single: AtomicBool::new(false),
            etag: Mutex::new(None),
        })
    }

    // ---- state accessors -------------------------------------------------

    pub fn status(&self) -> JobStatus {
        status_from_u8(self.status.load(Ordering::SeqCst))
    }

    pub fn set_status(&self, status: JobStatus) {
        self.status.store(status_to_u8(status), Ordering::SeqCst);
    }

    pub fn dest(&self) -> Destination {
        lock(&self.dest).clone()
    }

    pub fn set_filename(&self, filename: impl Into<String>) {
        lock(&self.dest).filename = filename.into();
    }

    pub fn mark_removed(&self) {
        self.removed.store(true, Ordering::SeqCst);
        self.request_stop();
    }

    pub fn is_removed(&self) -> bool {
        self.removed.load(Ordering::SeqCst)
    }

    /// Flag the job as cancelled so the worker, upon stopping, records
    /// `Cancelled` instead of `Paused`.
    pub fn mark_cancelled(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Clear the cancelled flag when a job is retried from a cancelled state.
    pub fn clear_cancelled(&self) {
        self.cancelled.store(false, Ordering::SeqCst);
    }

    pub fn request_stop(&self) {
        // `send` would refuse when no worker holds a receiver (e.g. between a
        // pause and the next resume), so use `send_replace`, which always wins.
        self.stop.send_replace(true);
    }

    pub fn clear_stop(&self) {
        self.stop.send_replace(false);
    }

    pub fn is_stopping(&self) -> bool {
        *self.stop.borrow()
    }

    pub fn completed_at(&self) -> Option<i64> {
        *lock(&self.completed_at)
    }

    pub fn error(&self) -> Option<String> {
        lock(&self.error).clone()
    }

    pub fn set_error(&self, message: Option<String>) {
        *lock(&self.error) = message;
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::SeqCst)
    }

    pub fn speed(&self) -> u64 {
        self.speed.load(Ordering::Relaxed)
    }

    pub fn reset_speed(&self) {
        self.speed.store(0, Ordering::Relaxed);
    }

    pub fn set_completed_at(&self, value: Option<i64>) {
        *lock(&self.completed_at) = value;
    }

    pub fn progress_bytes(&self) -> u64 {
        let segments = lock(&self.segments);
        segments
            .iter()
            .map(|s| s.cursor().saturating_sub(s.start))
            .sum()
    }

    fn all_done(&self) -> bool {
        let segments = lock(&self.segments);
        !segments.is_empty() && segments.iter().all(|s| s.is_done())
    }

    pub fn view(&self) -> JobView {
        let dest = self.dest();
        let (total, downloaded, segments): (u64, u64, Vec<SegmentView>) = {
            let segments = lock(&self.segments);
            let total = self.total.load(Ordering::SeqCst);
            let downloaded: u64 = segments
                .iter()
                .map(|s| s.cursor().saturating_sub(s.start))
                .sum();
            (
                total,
                downloaded,
                segments.iter().map(|s| s.view()).collect(),
            )
        };
        let total = if total == 0 { 0 } else { total };
        let downloaded = if total == 0 {
            downloaded
        } else {
            downloaded.min(total)
        };
        let speed = self.speed.load(Ordering::Relaxed);
        let eta = if total > downloaded && speed > 0 {
            (total - downloaded) / speed
        } else {
            0
        };
        let connections = if segments.is_empty() {
            self.connections
        } else {
            segments.len() as u32
        };
        JobView {
            id: self.id.clone(),
            url: self.url.to_string(),
            filename: dest.filename.clone(),
            dir: dest.dir.to_string_lossy().into_owned(),
            dest: dest.dest().to_string_lossy().into_owned(),
            category: self.category.clone(),
            status: self.status(),
            total_bytes: total,
            downloaded_bytes: downloaded,
            speed_bps: speed,
            connections,
            active_connections: self.active.load(Ordering::Relaxed),
            eta_secs: eta,
            error: self.error(),
            created_at: self.created_at,
            completed_at: self.completed_at(),
            segments,
        }
    }

    pub fn emit(&self, ctx: &Ctx) {
        let _ = ctx.events.send(Event::Job { job: self.view() });
    }

    // ---- lifecycle -------------------------------------------------------

    /// Drop all progress: used by `retry` and by the "server ignores Range"
    /// fallback.
    pub async fn wipe_progress(&self) -> Result<()> {
        let dest = self.dest();
        lock(&self.segments).clear();
        self.total.store(0, Ordering::SeqCst);
        self.speed.store(0, Ordering::Relaxed);
        *lock(&self.etag) = None;
        self.force_single.store(false, Ordering::SeqCst);
        for path in [dest.part(), dest.meta()] {
            match tokio::fs::remove_file(&path).await {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_context(path, e)),
            }
        }
        Ok(())
    }

    /// Save resume metadata atomically next to the partial file.
    pub async fn save_meta(&self) -> Result<()> {
        // Scope the lock tightly: a `MutexGuard` must never be alive across an
        // `.await`, or the whole job future stops being `Send`.
        let (meta, dest) = {
            let segments = lock(&self.segments);
            if segments.is_empty() {
                return Ok(());
            }
            let meta = ResumeMeta {
                version: META_VERSION,
                url: self.url.to_string(),
                total: self.total.load(Ordering::SeqCst),
                etag: lock(&self.etag).clone(),
                updated_at: unix_now(),
                segments: segments
                    .iter()
                    .map(|s| SegmentMeta {
                        start: s.start,
                        end: s.end.load(Ordering::Relaxed),
                        cursor: s.cursor(),
                    })
                    .collect(),
            };
            (meta, self.dest())
        };

        let path = dest.meta();
        let tmp = PathBuf::from(format!("{}.tmp", path.display()));
        let text = serde_json::to_vec(&meta)?;
        tokio::fs::write(&tmp, text)
            .await
            .map_err(|e| io_context(&tmp, e))?;
        tokio::fs::rename(&tmp, &path)
            .await
            .map_err(|e| io_context(&path, e))?;
        Ok(())
    }

    pub async fn run(self: &Arc<Self>, ctx: &Ctx) -> Result<()> {
        self.clear_stop();
        self.set_error(None);
        self.speed.store(0, Ordering::Relaxed);
        let mut tried_single = false;
        loop {
            let result = self.attempt(ctx).await;
            if self.retry_single.swap(false, Ordering::SeqCst) && !tried_single {
                tried_single = true;
                tracing::info!(job = %self.id, "server ignores Range; restarting as a single stream");
                self.force_single.store(true, Ordering::SeqCst);
                self.wipe_progress().await?;
                continue;
            }
            return result;
        }
    }

    async fn attempt(self: &Arc<Self>, ctx: &Ctx) -> Result<()> {
        let settings = ctx.settings.read().await.clone();

        self.set_status(JobStatus::Connecting);
        self.emit(ctx);

        let probe = match net::probe(&ctx.http, &self.url, &self.headers).await {
            Ok(probe) => probe,
            Err(err) => return self.fail(ctx, err).await,
        };
        if self.is_stopping() {
            self.set_status(JobStatus::Paused);
            self.speed.store(0, Ordering::Relaxed);
            self.emit(ctx);
            return Ok(());
        }
        self.apply_probe(ctx, &probe);

        // A zero-byte resource needs no connections at all.
        if probe.total == Some(0) {
            return self.finish_empty(ctx).await;
        }

        let restored = self.restore(&probe)?;
        if !restored {
            let plan = self.build_plan(&settings, &probe);
            *lock(&self.segments) = plan;
        }

        let dest = self.dest();
        if let Err(err) = tokio::fs::create_dir_all(&dest.dir).await {
            return self.fail(ctx, io_context(&dest.dir, err)).await;
        }
        let file = match self.open_part(probe.total, restored) {
            Ok(file) => file,
            Err(err) => return self.fail(ctx, err).await,
        };

        self.set_status(JobStatus::Downloading);
        self.set_error(None);
        self.emit(ctx);

        let ticker = tokio::spawn(ticker_task(self.clone(), ctx.clone()));
        let file = Arc::new(file);
        let initial = lock(&self.segments).clone();
        let mut set = tokio::task::JoinSet::new();
        for segment in initial {
            set.spawn(worker(
                self.clone(),
                segment,
                ctx.clone(),
                file.clone(),
                settings.clone(),
                self.stop.subscribe(),
            ));
        }

        let mut first_error: Option<Error> = None;
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(Error::msg(format!("download worker failed: {err}")));
                    }
                }
            }
        }
        ticker.abort();

        if self.is_stopping() || self.is_removed() {
            self.speed.store(0, Ordering::Relaxed);
            self.set_status(if self.is_cancelled() {
                JobStatus::Cancelled
            } else {
                JobStatus::Paused
            });
            self.save_meta().await.ok();
            self.emit(ctx);
            return Ok(());
        }

        if let Some(err) = first_error {
            if matches!(err, Error::RangeIgnored) {
                self.retry_single.store(true, Ordering::SeqCst);
                return Err(err);
            }
            return self.fail(ctx, err).await;
        }

        if !self.all_done() {
            return self
                .fail(ctx, Error::msg("download ended before every segment finished"))
                .await;
        }

        self.complete(ctx, &file).await
    }

    fn apply_probe(self: &Arc<Self>, ctx: &Ctx, probe: &Probe) {
        if let Some(total) = probe.total {
            self.total.store(total, Ordering::SeqCst);
        }
        *lock(&self.etag) = probe.etag.clone();

        if self.explicit_name {
            return;
        }
        let suggested = probe
            .filename
            .clone()
            .or_else(|| util::filename_from_url(&probe.final_url));
        let Some(suggested) = suggested else { return };

        let mut dest = lock(&self.dest);
        if dest.filename == suggested {
            return;
        }
        // Never retitle once partial data exists on disk: resume is keyed by the
        // destination path.
        if dest.part().exists() || dest.meta().exists() {
            return;
        }
        let unique = util::unique_destination(&dest.dir, &suggested);
        if let Some(name) = unique.file_name() {
            dest.filename = name.to_string_lossy().into_owned();
        }
        drop(dest);
        self.emit(ctx);
    }

    fn build_plan(&self, settings: &Settings, probe: &Probe) -> Vec<Arc<Segment>> {
        let total = probe.total;
        let max_connections = self
            .connections
            .min(settings.max_connections.max(1))
            .max(1);
        let min_segment = settings.min_segment_bytes.max(64 * 1024);

        let parallel = probe.accept_ranges
            && !self.force_single.load(Ordering::SeqCst)
            && max_connections > 1
            && matches!(total, Some(t) if t >= min_segment.saturating_mul(2));

        let Some(total) = total else {
            return vec![Segment::new(0, 0, UNKNOWN_END, 0)];
        };
        if !parallel {
            return vec![Segment::new(0, 0, total.saturating_sub(1), 0)];
        }

        let count = ((max_connections as u64).min(total / min_segment).max(1)) as u32;
        let chunk = total.div_ceil(count as u64);
        (0..count)
            .map(|i| {
                let start = i as u64 * chunk;
                let end = ((i as u64 + 1) * chunk).min(total) - 1;
                Segment::new(i, start, end, start)
            })
            .collect()
    }

    /// Try to resume from `<dest>.tidemeta`. Returns false when the metadata is
    /// missing, corrupt or describes a resource that has changed.
    fn restore(&self, probe: &Probe) -> Result<bool> {
        let dest = self.dest();
        let (part, meta_path) = (dest.part(), dest.meta());
        if !part.exists() || !meta_path.exists() {
            return Ok(false);
        }
        let Ok(text) = std::fs::read_to_string(&meta_path) else {
            return Ok(false);
        };
        let Ok(meta) = serde_json::from_str::<ResumeMeta>(&text) else {
            return Ok(false);
        };
        if meta.version != META_VERSION {
            return Ok(false);
        }
        let Some(total) = probe.total else {
            // Unknown length cannot be resumed safely.
            return Ok(false);
        };
        if meta.total != total {
            return Ok(false);
        }
        if let (Some(old), Some(new)) = (&meta.etag, &probe.etag) {
            if old != new {
                return Ok(false);
            }
        }
        let mut segments = Vec::with_capacity(meta.segments.len());
        let mut covered = 0u64;
        for (index, seg) in meta.segments.iter().enumerate() {
            if seg.cursor < seg.start || seg.cursor > seg.end.saturating_add(1) {
                return Ok(false);
            }
            covered = covered.saturating_add(seg.end.saturating_sub(seg.start) + 1);
            segments.push(Segment::new(
                index as u32,
                seg.start,
                seg.end,
                seg.cursor,
            ));
        }
        if covered != total || segments.is_empty() {
            return Ok(false);
        }
        *lock(&self.segments) = segments;
        self.total.store(total, Ordering::SeqCst);
        tracing::info!(job = %self.id, segments = meta.segments.len(), "resuming from saved metadata");
        Ok(true)
    }

    fn open_part(&self, total: Option<u64>, resumed: bool) -> Result<File> {
        let dest = self.dest();
        let part = dest.part();
        if !resumed {
            // Stale partial data from a failed attempt is not reusable.
            let _ = std::fs::remove_file(&part);
            let _ = std::fs::remove_file(dest.meta());
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(!resumed)
            .open(&part)
            .map_err(|e| io_context(&part, e))?;
        match total {
            Some(total) => {
                file.set_len(total).map_err(|e| io_context(&part, e))?;
            }
            None => {
                // Unknown length: start from zero, writes extend the file.
                file.set_len(0).map_err(|e| io_context(&part, e))?;
            }
        }
        Ok(file)
    }

    async fn finish_empty(self: &Arc<Self>, ctx: &Ctx) -> Result<()> {
        let dest = self.dest();
        tokio::fs::create_dir_all(&dest.dir)
            .await
            .map_err(|e| io_context(&dest.dir, e))?;
        let part = dest.part();
        let file = File::create(&part).map_err(|e| io_context(&part, e))?;
        self.total.store(0, Ordering::SeqCst);
        self.complete(ctx, &file).await
    }

    async fn complete(self: &Arc<Self>, ctx: &Ctx, file: &File) -> Result<()> {
        if self.is_removed() {
            return Err(Error::Cancelled);
        }
        let dest = self.dest();
        let (part, meta) = (dest.part(), dest.meta());
        file.sync_all().map_err(|e| io_context(&part, e))?;

        // The destination may have appeared while we were downloading (another
        // job, another program). Never overwrite silently.
        let mut final_path = dest.dest();
        if final_path.exists() {
            final_path = util::unique_destination(&dest.dir, &dest.filename);
            if let Some(name) = final_path.file_name() {
                self.set_filename(name.to_string_lossy().into_owned());
            }
        }

        tokio::fs::rename(&part, &final_path)
            .await
            .map_err(|e| io_context(&final_path, e))?;
        let _ = tokio::fs::remove_file(&meta).await;

        if self.total.load(Ordering::SeqCst) == 0 {
            // Unknown-length stream: the byte count is the final size.
            self.total
                .store(self.progress_bytes(), Ordering::SeqCst);
        }
        self.speed.store(0, Ordering::Relaxed);
        *lock(&self.completed_at) = Some(unix_now());
        self.set_status(JobStatus::Completed);
        self.set_error(None);
        self.emit(ctx);
        tracing::info!(job = %self.id, path = %final_path.display(), "download complete");
        Ok(())
    }

    async fn fail(self: &Arc<Self>, ctx: &Ctx, err: Error) -> Result<()> {
        if matches!(err, Error::Cancelled) || self.is_removed() {
            self.set_status(JobStatus::Paused);
            self.speed.store(0, Ordering::Relaxed);
            self.emit(ctx);
            return Ok(());
        }
        tracing::warn!(job = %self.id, error = %err, "download failed");
        self.set_error(Some(format!("{}: {err}", err.kind())));
        self.set_status(JobStatus::Failed);
        self.speed.store(0, Ordering::Relaxed);
        self.save_meta().await.ok();
        self.emit(ctx);
        Err(err)
    }

    // ---- work stealing ---------------------------------------------------

    /// Take the upper half of the largest remaining range.
    ///
    /// Called by a connection that just finished its own range. Returns `None`
    /// when everything left is smaller than two minimum segments, at which point
    /// the connection exits.
    fn steal(&self, min_segment: u64) -> Option<Arc<Segment>> {
        let mut segments = lock(&self.segments);
        if segments.len() >= MAX_SEGMENTS {
            return None;
        }
        let threshold = min_segment.saturating_mul(2);
        let mut best: Option<usize> = None;
        let mut best_remaining = 0u64;
        for (index, segment) in segments.iter().enumerate() {
            if segment.is_unknown() {
                continue;
            }
            let remaining = segment.remaining();
            if remaining >= threshold && remaining > best_remaining {
                best = Some(index);
                best_remaining = remaining;
            }
        }
        let index = best?;
        let new_index = segments.len() as u32;
        let upper = split_off(&segments[index], min_segment, new_index)?;
        segments.push(upper.clone());
        Some(upper)
    }
}

struct ActiveGuard(Arc<Job>);

impl ActiveGuard {
    fn new(job: Arc<Job>) -> Self {
        job.active.fetch_add(1, Ordering::Relaxed);
        Self(job)
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn wait_stop(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// One connection: stream its range, then steal more work until nothing is left.
async fn worker(
    job: Arc<Job>,
    mut segment: Arc<Segment>,
    ctx: Ctx,
    file: Arc<File>,
    settings: Settings,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        match stream_segment(&job, &segment, &ctx, &file, &settings, &mut stop).await {
            Ok(()) => {}
            Err(Error::Cancelled) => return Ok(()),
            Err(err) => return Err(err),
        }
        if *stop.borrow() {
            return Ok(());
        }
        match job.steal(settings.min_segment_bytes.max(64 * 1024)) {
            Some(next) => {
                tracing::trace!(job = %job.id, segment = next.index, "stole half of the largest remaining range");
                job.emit(&ctx);
                segment = next;
            }
            None => return Ok(()),
        }
    }
}

async fn stream_segment(
    job: &Arc<Job>,
    segment: &Arc<Segment>,
    ctx: &Ctx,
    file: &File,
    settings: &Settings,
    stop: &mut watch::Receiver<bool>,
) -> Result<()> {
    let mut failures = 0u32;
    loop {
        if *stop.borrow() {
            return Err(Error::Cancelled);
        }
        let start = segment.cursor();
        let end = segment.end.load(Ordering::Relaxed);
        if segment.is_done() || (end != UNKNOWN_END && start > end) {
            return Ok(());
        }

        let if_range = lock(&job.etag).clone();
        let response = tokio::select! {
            _ = wait_stop(stop) => return Err(Error::Cancelled),
            result = net::request_range(&ctx.http, &job.url, &job.headers, start, end, if_range.as_deref()) => result?,
        };

        let status = response.status();
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            return Err(Error::RangesUnsupported);
        }
        // A 200 in answer to a mid-file range means the server ignored Range.
        if status == reqwest::StatusCode::OK && start > 0 {
            return Err(Error::RangeIgnored);
        }
        if status != reqwest::StatusCode::PARTIAL_CONTENT
            && status != reqwest::StatusCode::OK
        {
            return Err(Error::msg(format!("HTTP {status}")));
        }

        let _active = ActiveGuard::new(job.clone());
        let mut stream = response.bytes_stream();
        let mut saw_eof = false;
        loop {
            let next = tokio::select! {
                _ = wait_stop(stop) => return Err(Error::Cancelled),
                chunk = stream.next() => chunk,
            };
            match next {
                Some(Ok(chunk)) => {
                    write_chunk(job, segment, ctx, file, chunk, stop).await?;
                }
                Some(Err(err)) => {
                    tracing::debug!(job = %job.id, segment = segment.index, error = %err, "connection dropped, resuming range");
                    break;
                }
                None => {
                    saw_eof = true;
                    break;
                }
            }
        }

        if *stop.borrow() {
            return Err(Error::Cancelled);
        }

        if saw_eof {
            if segment.is_done() {
                return Ok(());
            }
            let end = segment.end.load(Ordering::Relaxed);
            if end == UNKNOWN_END {
                // End of an unknown-length stream: EOF is the terminator.
                segment.mark_done();
                job.total.store(segment.cursor(), Ordering::SeqCst);
                return Ok(());
            }
            if segment.cursor() > end {
                return Ok(());
            }
            // Premature EOF. Some servers rotate connections; just re-issue the
            // remaining range.
            failures += 1;
            if failures > 30 {
                return Err(Error::msg("the server keeps closing the connection early"));
            }
        } else {
            failures += 1;
            if failures > 30 {
                return Err(Error::msg("too many connection failures"));
            }
        }

        let paused = tokio::select! {
            _ = wait_stop(stop) => true,
            _ = tokio::time::sleep(Duration::from_millis(200 + failures as u64 * 150)) => false,
        };
        if paused {
            return Err(Error::Cancelled);
        }
        let _ = settings;
    }
}

async fn write_chunk(
    job: &Arc<Job>,
    segment: &Arc<Segment>,
    ctx: &Ctx,
    file: &File,
    mut chunk: bytes::Bytes,
    stop: &mut watch::Receiver<bool>,
) -> Result<()> {
    let cursor = segment.cursor();
    let end = segment.end.load(Ordering::Relaxed);
    if end != UNKNOWN_END && cursor > end {
        return Ok(());
    }
    // A concurrent steal may have shortened our range while this chunk was in
    // flight; trim it instead of writing past the new boundary.
    if end != UNKNOWN_END && cursor + chunk.len() as u64 > end + 1 {
        let keep = (end - cursor + 1) as usize;
        chunk = chunk.slice(..keep);
    }
    if chunk.is_empty() {
        return Ok(());
    }
    let length = chunk.len() as u64;

    // `pwrite` into a page-cached file is a short syscall; doing it inline is
    // cheaper than a `spawn_blocking` round trip per 8 KiB of body.
    util::write_at(file, &chunk, cursor).map_err(|e| io_context(job.dest().part(), e))?;
    segment.cursor.store(cursor + length, Ordering::SeqCst);

    if ctx.limiter.rate() > 0 {
        tokio::select! {
            _ = wait_stop(stop) => return Err(Error::Cancelled),
            _ = ctx.limiter.consume(length) => {}
        }
    }
    Ok(())
}

fn ticker_task(job: Arc<Job>, ctx: Ctx) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_bytes = job.progress_bytes();
        let mut last_at = Instant::now();
        let mut tick = 0u32;
        loop {
            tokio::time::sleep(TICK).await;
            if job.is_stopping() || job.status() != JobStatus::Downloading {
                return;
            }
            let now = job.progress_bytes();
            let elapsed = last_at.elapsed().as_secs_f64().max(0.001);
            let bps = (now.saturating_sub(last_bytes) as f64 / elapsed) as u64;
            job.speed.store(bps, Ordering::Relaxed);
            last_bytes = now;
            last_at = Instant::now();
            tick = tick.wrapping_add(1);
            if tick % 2 == 0 {
                job.save_meta().await.ok();
            }
            job.emit(&ctx);
        }
    })
}

/// Rewrite the visible filename after `complete` had to de-duplicate it.
impl Job {
    pub fn finished_path(&self) -> PathBuf {
        self.dest().dest()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::UNKNOWN_END;

    fn job_with_segments() -> Arc<Job> {
        let job = Job::new(
            "test".into(),
            Url::parse("https://example.com/x").unwrap(),
            PathBuf::from("/tmp"),
            "x".into(),
            true,
            BTreeMap::new(),
            8,
            String::new(),
            0,
        );
        let segs = vec![
            Segment::new(0, 0, 99, 100),
            Segment::new(1, 100, 199, 150),
            Segment::new(2, 200, 299, 200),
        ];
        *lock(&job.segments) = segs;
        job
    }

    #[test]
    fn steals_from_the_largest_remaining_range() {
        let job = job_with_segments();
        let stolen = job.steal(10).expect("should steal");
        assert_eq!(stolen.start, 250);
        assert_eq!(stolen.end.load(Ordering::Relaxed), 299);
        assert_eq!(job.segments.lock().unwrap().len(), 4);
        // Victim now ends just before the new segment.
        let segs = job.segments.lock().unwrap();
        let victim = segs.iter().find(|s| s.start == 200).unwrap();
        assert_eq!(victim.end.load(Ordering::Relaxed), 249);
    }

    #[test]
    fn unknown_length_segments_are_never_stolen() {
        let job = Job::new(
            "t2".into(),
            Url::parse("https://example.com/y").unwrap(),
            PathBuf::from("/tmp"),
            "y".into(),
            true,
            BTreeMap::new(),
            8,
            String::new(),
            0,
        );
        *lock(&job.segments) = vec![Segment::new(0, 0, UNKNOWN_END, 0)];
        assert!(job.steal(1).is_none());
    }

    #[test]
    fn progress_counts_from_segment_cursors() {
        let job = job_with_segments();
        job.total.store(300, Ordering::SeqCst);
        let view = job.view();
        assert_eq!(view.downloaded_bytes, 100 + 50 + 0);
        assert_eq!(view.total_bytes, 300);
        assert!((view.progress() - 0.5).abs() < f32::EPSILON);
    }
}
