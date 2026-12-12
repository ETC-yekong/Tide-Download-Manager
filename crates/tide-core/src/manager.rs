//! The queue and the public engine API.
//!
//! `Manager` owns every job, persists the queue, enforces the concurrency and
//! speed limits and fans state changes out to subscribers. It is the only place
//! that mutates the job set; the daemon is a thin IPC shell around it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{broadcast, Mutex as AsyncMutex, RwLock, Semaphore};
use tide_ipc::{unix_now, AddParams, ApiError, Event, JobStatus, JobView, Settings, StatsView};
use url::Url;

use crate::error::Error;
use crate::job::{Ctx, Job};
use crate::limiter::RateLimiter;
use crate::net;
use crate::util::{self, Destination};

const STATE_VERSION: u32 = 1;
const EVENT_BUFFER: usize = 256;

type ApiResult<T> = std::result::Result<T, ApiError>;

pub struct Manager {
    jobs: RwLock<HashMap<String, Arc<Job>>>,
    /// Insertion order; `list` returns newest first.
    order: RwLock<Vec<String>>,
    settings: Arc<RwLock<Settings>>,
    events: broadcast::Sender<Event>,
    limiter: Arc<RateLimiter>,
    http: reqwest::Client,
    semaphore: RwLock<Arc<Semaphore>>,
    state_path: PathBuf,
    settings_path: PathBuf,
    save_lock: AsyncMutex<()>,
    pub started_at: Instant,
    next_id: AtomicU64,
}

#[derive(Serialize, Deserialize, Default)]
struct StateFile {
    version: u32,
    jobs: Vec<PersistedJob>,
}

#[derive(Serialize, Deserialize)]
struct PersistedJob {
    id: String,
    url: String,
    dir: String,
    filename: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    headers: std::collections::BTreeMap<String, String>,
    connections: u32,
    created_at: i64,
    completed_at: Option<i64>,
    error: Option<String>,
    #[serde(default)]
    explicit_name: bool,
    status: JobStatus,
}

impl PersistedJob {
    fn from_job(job: &Job) -> Self {
        let dest = job.dest();
        Self {
            id: job.id.clone(),
            url: job.url.to_string(),
            dir: dest.dir.to_string_lossy().into_owned(),
            filename: dest.filename,
            category: job.category.clone(),
            headers: job.headers.clone(),
            connections: job.connections,
            created_at: job.created_at,
            completed_at: job.completed_at(),
            error: job.error(),
            explicit_name: job.explicit_name,
            status: job.status(),
        }
    }
}

fn bad_request(err: Error) -> ApiError {
    match err {
        Error::Invalid(message) => ApiError::invalid_params(message),
        Error::NotFound(id) => ApiError::not_found(&id),
        other => ApiError::internal(other.to_string()),
    }
}

impl Manager {
    /// Load the persisted queue and settings. `settings_path` is where
    /// `settings_set` writes; the daemon points it at the config directory.
    pub async fn load(
        settings: Settings,
        data_dir: PathBuf,
        settings_path: PathBuf,
    ) -> ApiResult<Arc<Self>> {
        tokio::fs::create_dir_all(&data_dir)
            .await
            .map_err(|e| ApiError::internal(format!("cannot create {}: {e}", data_dir.display())))?;
        let http = net::build_client(&settings.user_agent).map_err(|e| bad_request(e))?;
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let manager = Arc::new(Self {
            jobs: RwLock::new(HashMap::new()),
            order: RwLock::new(Vec::new()),
            settings: Arc::new(RwLock::new(settings.clone())),
            events,
            limiter: Arc::new(RateLimiter::new(settings.speed_limit_bps)),
            http,
            semaphore: RwLock::new(Arc::new(Semaphore::new(
                settings.max_concurrent_jobs.max(1) as usize,
            ))),
            state_path: data_dir.join("jobs.json"),
            settings_path,
            save_lock: AsyncMutex::new(()),
            started_at: Instant::now(),
            next_id: AtomicU64::new(1),
        });
        manager.restore_queue().await;
        manager.auto_resume().await;
        Ok(manager)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub fn event_sender(&self) -> broadcast::Sender<Event> {
        self.events.clone()
    }

    pub async fn settings(&self) -> Settings {
        self.settings.read().await.clone()
    }

    fn ctx(&self) -> Ctx {
        Ctx {
            http: self.http.clone(),
            settings: self.settings.clone(),
            events: self.events.clone(),
            limiter: self.limiter.clone(),
        }
    }

    // ---- queue -----------------------------------------------------------

    pub async fn add(self: &Arc<Self>, params: AddParams) -> ApiResult<JobView> {
        let raw = params.url.trim().to_string();
        let url = Url::parse(&raw)
            .map_err(|e| ApiError::invalid_params(format!("invalid URL: {e}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(ApiError::invalid_params(
                "only http:// and https:// URLs are supported",
            ));
        }

        let settings = self.settings.read().await.clone();
        let dir = match params.dir.as_deref().filter(|d| !d.trim().is_empty()) {
            Some(dir) => util::absolutize(&util::expand_tilde(dir)),
            None => util::absolutize(&util::expand_tilde(&settings.download_dir)),
        };

        let explicit_name = params.filename.is_some();
        let requested = match params.filename {
            Some(name) => util::sanitize_filename(&name)
                .ok_or_else(|| ApiError::invalid_params("the requested filename is empty or invalid"))?,
            None => util::filename_from_url(&url).unwrap_or_else(|| "download".to_string()),
        };

        // File-type categorisation: when enabled, the job is stored under
        // `<dir>/<category>/`. An explicit `category` overrides the one derived
        // from the filename; otherwise the extension decides.
        let category = if settings.categorize_by_type {
            match params.category.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
                Some(cat) => util::sanitize_category(cat).to_string(),
                None => tide_ipc::category_for_filename(&requested).to_string(),
            }
        } else {
            String::new()
        };
        let dir = if category.is_empty() {
            dir
        } else {
            dir.join(&category)
        };

        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| ApiError::invalid_params(format!("cannot create {}: {e}", dir.display())))?;

        let unique = util::unique_destination(&dir, &requested);
        let filename = unique
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or(requested);

        let max_connections = settings.max_connections.max(1);
        let connections = tide_ipc::normalize_connections(
            params.connections.unwrap_or(max_connections),
        )
        .min(max_connections)
        .max(1);

        let id = self.new_id().await;
        let job = Job::new(
            id.clone(),
            url,
            dir,
            filename,
            explicit_name,
            params.headers.unwrap_or_default(),
            connections,
            category,
            unix_now(),
        );

        {
            let mut jobs = self.jobs.write().await;
            jobs.insert(id.clone(), job.clone());
            self.order.write().await.push(id.clone());
        }

        if !params.start.unwrap_or(true) {
            job.set_status(JobStatus::Paused);
        }
        job.emit(&self.ctx());
        self.save_state().await.ok();

        if params.start.unwrap_or(true) {
            self.spawn_run(&job);
        }
        Ok(job.view())
    }

    pub async fn list(&self) -> Vec<JobView> {
        let order = self.order.read().await.clone();
        let jobs = self.jobs.read().await;
        order
            .iter()
            .rev()
            .filter_map(|id| jobs.get(id))
            .map(|job| job.view())
            .collect()
    }

    pub async fn get(&self, id: &str) -> ApiResult<JobView> {
        Ok(self.find(id).await?.view())
    }

    async fn find(&self, id: &str) -> ApiResult<Arc<Job>> {
        self.jobs
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(id))
    }

    pub async fn pause(self: &Arc<Self>, id: &str) -> ApiResult<JobView> {
        let job = self.find(id).await?;
        job.request_stop();
        job.set_status(JobStatus::Paused);
        job.reset_speed();
        job.emit(&self.ctx());
        self.save_state().await.ok();
        Ok(job.view())
    }

    pub async fn resume(self: &Arc<Self>, id: &str) -> ApiResult<JobView> {
        let job = self.find(id).await?;
        if job.status() == JobStatus::Completed {
            return Ok(job.view());
        }
        if job.status() == JobStatus::Cancelled {
            return Err(ApiError::new(
                "invalid_state",
                "a cancelled job cannot be resumed; use retry instead",
            ));
        }
        job.clear_cancelled();
        job.set_error(None);
        job.set_status(JobStatus::Queued);
        job.emit(&self.ctx());
        self.spawn_run(&job);
        Ok(job.view())
    }

    pub async fn retry(self: &Arc<Self>, id: &str) -> ApiResult<JobView> {
        let job = self.find(id).await?;
        if job.running.load(Ordering::SeqCst) {
            return Err(ApiError::new(
                "busy",
                "pause the job before retrying it",
            ));
        }
        job.wipe_progress().await.map_err(bad_request)?;
        job.set_error(None);
        job.set_completed_at(None);
        job.clear_cancelled();
        job.set_status(JobStatus::Queued);
        job.emit(&self.ctx());
        self.spawn_run(&job);
        self.save_state().await.ok();
        Ok(job.view())
    }

    /// Stop a job and mark it cancelled, discarding resumable progress. Unlike
    /// `remove`, the entry stays in the list so the user can see what happened;
    /// unlike `pause`, a cancelled job is terminal and will not auto-resume.
    /// Already-finished jobs (completed, failed, cancelled) are rejected.
    pub async fn cancel(self: &Arc<Self>, id: &str) -> ApiResult<JobView> {
        let job = self.find(id).await?;
        if job.status().is_finished() {
            return Err(ApiError::new(
                "invalid_state",
                "a finished job cannot be cancelled",
            ));
        }
        job.mark_cancelled();
        job.request_stop();
        // If no worker is running (e.g. a queued job), the stop flag will be
        // honoured on the next run; set the terminal state directly so the UI
        // reflects it immediately.
        if !job.running.load(Ordering::SeqCst) {
            job.set_status(JobStatus::Cancelled);
            job.reset_speed();
            job.wipe_progress().await.map_err(bad_request)?;
            job.emit(&self.ctx());
            self.save_state().await.ok();
        }
        Ok(job.view())
    }

    pub async fn remove(&self, id: &str, delete_files: bool) -> ApiResult<()> {
        let job = {
            let mut jobs = self.jobs.write().await;
            jobs.remove(id).ok_or_else(|| ApiError::not_found(id))?
        };
        self.order.write().await.retain(|existing| existing != id);
        job.mark_removed();
        if delete_files {
            let dest = job.dest();
            for path in [dest.dest(), dest.part(), dest.meta()] {
                match tokio::fs::remove_file(&path).await {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => tracing::warn!(path = %path.display(), error = %e, "could not delete"),
                }
            }
        }
        let _ = self.events.send(Event::Removed { id: id.to_string() });
        self.save_state().await.ok();
        Ok(())
    }

    pub async fn pause_all(self: &Arc<Self>) -> ApiResult<()> {
        let ids: Vec<String> = self.jobs.read().await.keys().cloned().collect();
        for id in ids {
            self.pause(&id).await.ok();
        }
        Ok(())
    }

    pub async fn resume_all(self: &Arc<Self>) -> ApiResult<()> {
        let ids: Vec<String> = {
            let order = self.order.read().await;
            order.clone()
        };
        for id in ids {
            if let Ok(job) = self.find(&id).await {
                if matches!(job.status(), JobStatus::Paused | JobStatus::Failed) {
                    self.resume(&id).await.ok();
                }
            }
        }
        Ok(())
    }

    pub async fn stats(&self) -> StatsView {
        let jobs = self.jobs.read().await;
        let mut speed = 0u64;
        let mut active = 0u32;
        let mut downloaded = 0u64;
        for job in jobs.values() {
            speed = speed.saturating_add(job.speed());
            downloaded = downloaded.saturating_add(job.progress_bytes());
            if job.status().is_active() {
                active += 1;
            }
        }
        StatsView {
            speed_bps: speed,
            active_jobs: active,
            total_jobs: jobs.len() as u32,
            downloaded_bytes: downloaded,
        }
    }

    pub async fn update_settings(&self, patch: Value) -> ApiResult<Settings> {
        let current = self.settings.read().await.clone();
        let mut base = serde_json::to_value(&current)
            .map_err(|e| ApiError::internal(format!("cannot read settings: {e}")))?;
        merge_json(&mut base, patch);
        let mut next: Settings = serde_json::from_value(base)
            .map_err(|e| ApiError::invalid_params(format!("invalid settings: {e}")))?;

        next.max_connections = tide_ipc::normalize_connections(next.max_connections);
        next.max_concurrent_jobs = next.max_concurrent_jobs.clamp(1, 16);
        next.min_segment_bytes = next.min_segment_bytes.clamp(64 * 1024, 64 * 1024 * 1024);
        if next.download_dir.trim().is_empty() {
            return Err(ApiError::invalid_params("download_dir must not be empty"));
        }
        next.download_dir = util::absolutize(&util::expand_tilde(&next.download_dir))
            .to_string_lossy()
            .into_owned();

        *self.settings.write().await = next.clone();
        self.limiter.set_rate(next.speed_limit_bps);
        *self.semaphore.write().await = Arc::new(Semaphore::new(next.max_concurrent_jobs as usize));

        if let Some(parent) = self.settings_path.parent() {
            tokio::fs::create_dir_all(parent).await.ok();
        }
        if let Ok(text) = serde_json::to_vec_pretty(&next) {
            let _ = tokio::fs::write(&self.settings_path, text).await;
        }
        self.save_state().await.ok();
        Ok(next)
    }

    pub async fn shutdown(&self) {
        let jobs: Vec<Arc<Job>> = self.jobs.read().await.values().cloned().collect();
        for job in jobs {
            job.request_stop();
            job.save_meta().await.ok();
        }
        self.save_state().await.ok();
    }

    // ---- internals -------------------------------------------------------

    fn spawn_run(self: &Arc<Self>, job: &Arc<Job>) {
        let manager = self.clone();
        let job = job.clone();
        tokio::spawn(async move {
            if job.running.swap(true, Ordering::SeqCst) {
                // A `resume` may arrive while the previous run is still winding
                // down. It has already set the status back to `queued`, and that
                // run's loop will pick the work up again.
                return;
            }
            loop {
                if job.status() != JobStatus::Queued || job.is_removed() {
                    break;
                }
                let semaphore = manager.semaphore.read().await.clone();
                let permit = semaphore.acquire_owned().await;
                // A pause can arrive while waiting for a slot.
                let ctx = manager.ctx();
                let result = if job.status() == JobStatus::Queued && !job.is_removed() {
                    job.run(&ctx).await
                } else {
                    Ok(())
                };
                drop(permit);
                if let Err(err) = result {
                    tracing::debug!(job = %job.id, error = %err, "job finished with an error");
                }
                manager.save_state().await.ok();
                if job.status() != JobStatus::Queued || job.is_removed() {
                    break;
                }
                tracing::debug!(job = %job.id, "restarting after a resume during shutdown");
            }
            job.running.store(false, Ordering::SeqCst);
        });
    }

    async fn new_id(&self) -> String {
        loop {
            let counter = self.next_id.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64)
                .unwrap_or(0);
            let mixed = counter
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add(nanos)
                .wrapping_add(std::process::id() as u64);
            let id = format!("{:08x}", (mixed ^ (mixed >> 32)) as u32);
            if !self.jobs.read().await.contains_key(&id) {
                return id;
            }
        }
    }

    async fn save_state(&self) -> ApiResult<()> {
        let _guard = self.save_lock.lock().await;
        let order = self.order.read().await.clone();
        let snapshot: Vec<PersistedJob> = {
            let jobs = self.jobs.read().await;
            order
                .iter()
                .filter_map(|id| jobs.get(id))
                .map(|job| PersistedJob::from_job(job))
                .collect()
        };
        let state = StateFile {
            version: STATE_VERSION,
            jobs: snapshot,
        };
        let text = serde_json::to_vec_pretty(&state)
            .map_err(|e| ApiError::internal(format!("cannot serialise the queue: {e}")))?;
        let tmp = PathBuf::from(format!("{}.tmp", self.state_path.display()));
        if let Some(parent) = self.state_path.parent() {
            tokio::fs::create_dir_all(parent).await.ok();
        }
        tokio::fs::write(&tmp, text)
            .await
            .map_err(|e| ApiError::internal(format!("cannot write {}: {e}", tmp.display())))?;
        tokio::fs::rename(&tmp, &self.state_path)
            .await
            .map_err(|e| ApiError::internal(format!("cannot replace the queue file: {e}")))?;
        Ok(())
    }

    async fn restore_queue(self: &Arc<Self>) {
        let text = match tokio::fs::read_to_string(&self.state_path).await {
            Ok(text) => text,
            Err(_) => return,
        };
        let state: StateFile = match serde_json::from_str(&text) {
            Ok(state) => state,
            Err(err) => {
                tracing::warn!(error = %err, "queue file is corrupt; starting empty");
                let backup = PathBuf::from(format!("{}.corrupt", self.state_path.display()));
                let _ = tokio::fs::rename(&self.state_path, backup).await;
                return;
            }
        };
        for entry in state.jobs {
            let Ok(url) = Url::parse(&entry.url) else {
                continue;
            };
            let job = Job::new(
                entry.id.clone(),
                url,
                PathBuf::from(&entry.dir),
                entry.filename,
                entry.explicit_name,
                entry.headers,
                entry.connections,
                entry.category,
                entry.created_at,
            );
            // Anything that was mid-flight when the daemon stopped is paused
            // until `auto_resume` decides otherwise.
            let status = match entry.status {
                JobStatus::Completed => JobStatus::Completed,
                JobStatus::Failed => JobStatus::Failed,
                JobStatus::Cancelled => JobStatus::Cancelled,
                _ => JobStatus::Paused,
            };
            job.set_status(status);
            job.set_error(entry.error);
            job.set_completed_at(entry.completed_at);
            self.jobs.write().await.insert(entry.id.clone(), job);
            self.order.write().await.push(entry.id);
        }
    }

    async fn auto_resume(self: &Arc<Self>) {
        let settings = self.settings.read().await.clone();
        if !settings.auto_resume {
            return;
        }
        let candidates: Vec<Arc<Job>> = {
            let jobs = self.jobs.read().await;
            jobs.values()
                .filter(|job| {
                    job.status() == JobStatus::Paused
                        && (job.dest().part().exists() || !job.dest().dest().exists())
                })
                .cloned()
                .collect()
        };
        for job in candidates {
            if job.dest().part().exists() {
                job.set_status(JobStatus::Queued);
                job.emit(&self.ctx());
                self.spawn_run(&job);
            }
        }
    }
}

fn merge_json(base: &mut Value, patch: Value) {
    match (base, patch) {
        (Value::Object(base_map), Value::Object(patch_map)) => {
            for (key, value) in patch_map {
                if value.is_null() {
                    continue;
                }
                match base_map.get_mut(&key) {
                    Some(slot) if slot.is_object() && value.is_object() => merge_json(slot, value),
                    _ => {
                        base_map.insert(key, value);
                    }
                }
            }
        }
        (base, patch) => *base = patch,
    }
}

/// Settings are stored next to the queue by default; the daemon overrides the
/// path with `$XDG_CONFIG_HOME/tide/settings.json`.
pub fn default_settings_path(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("settings.json")
}

/// Load settings from disk, falling back to defaults for missing or unknown
/// fields.
pub async fn load_settings(path: &std::path::Path) -> Settings {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|err| {
            tracing::warn!(path = %path.display(), error = %err, "invalid settings; using defaults");
            Settings::default()
        }),
        Err(_) => Settings::default(),
    }
}

/// Convenience for tests and the CLI: a manager rooted in a temp directory.
pub async fn ephemeral(settings: Settings, root: PathBuf) -> ApiResult<Arc<Manager>> {
    Manager::load(settings, root.clone(), default_settings_path(&root)).await
}

/// A destination for tests and for `add` when the caller supplies a full path.
pub fn destination(dir: PathBuf, filename: String) -> Destination {
    Destination { dir, filename }
}

/// Default wait for a job to reach a terminal state (used by `tide add --wait`).
pub const DEFAULT_WAIT: Duration = Duration::from_secs(60);
