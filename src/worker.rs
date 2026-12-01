use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::{broadcast, watch, Mutex, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::connection::RedisConnection;
use crate::error::{BullmqError, BullmqResult};
use crate::job::{Job, JobContext};

/// Type alias for the on_completed callback.
type CompletedCallback = Arc<dyn Fn(&Job<serde_json::Value>) + Send + Sync>;
/// Type alias for the on_failed callback.
type FailedCallback = Arc<dyn Fn(&Job<serde_json::Value>, &BullmqError) + Send + Sync>;
/// Type alias for the on_active callback.
type ActiveCallback = Arc<dyn Fn(&Job<serde_json::Value>) + Send + Sync>;
/// Type alias for the on_error callback.
type ErrorCallback = Arc<dyn Fn(&BullmqError) + Send + Sync>;
use crate::scripts::commands::{
    extend_lock, move_job_from_active_to_wait, move_stalled_jobs_to_wait, move_to_active,
    move_to_delayed, move_to_finished, update_job_scheduler,
};
use crate::scripts::ScriptLoader;
use crate::types::{MetricsOptions, RateLimiterOptions, WorkerOptions, DEFAULT_MAX_EVENTS};

const MARKER_BLOCK_TIMEOUT: Duration = Duration::from_secs(5);
const BLOCKING_CONN_RESPONSE_TIMEOUT: Duration = Duration::from_secs(6);
/// Grace period granted to a cancelled handler to exit cooperatively before
/// its future is dropped.
const CANCEL_GRACE_PERIOD: Duration = Duration::from_secs(5);

/// Registry of cancellation tokens for in-flight jobs, keyed by job id.
type Cancellations = Arc<std::sync::Mutex<HashMap<String, CancellationToken>>>;

/// Process-local worker lifecycle events, broadcast to every receiver
/// obtained via [`WorkerHandle::subscribe`].
///
/// This is the typed, Rust-idiomatic equivalent of Node BullMQ's worker-level
/// `EventEmitter` (`worker.on('completed' | 'failed' | ...)`). Events are
/// delivered over a [`tokio::sync::broadcast`] channel: a receiver that falls
/// behind the channel capacity misses the oldest events and observes
/// [`tokio::sync::broadcast::error::RecvError::Lagged`] before resuming. For
/// cross-process events use [`QueueEvents`](crate::QueueEvents) instead.
#[derive(Debug, Clone)]
pub enum WorkerEvent {
    /// A job was fetched and processing starts.
    Active { job: Job<serde_json::Value> },
    /// A job completed successfully.
    Completed { job: Job<serde_json::Value> },
    /// A job failed (per delivery — fires on retryable failures too, like the
    /// `on_failed` callback).
    Failed {
        job: Job<serde_json::Value>,
        reason: String,
    },
    /// Internal worker error (fetch loop, moveToActive, BZPOPMIN failures).
    Error { message: String },
    /// The worker found no more jobs to fetch (queue drained from this
    /// worker's perspective).
    Drained,
    /// Worker-local pause ([`WorkerHandle::pause`]).
    Paused,
    /// Worker-local resume ([`WorkerHandle::resume`]).
    Resumed,
    /// A job's processing future was cancelled via
    /// [`WorkerHandle::cancel_job`].
    Cancelled { job_id: String },
    /// The worker is rate limited; next fetch attempt at the embedded TTL
    /// (milliseconds).
    RateLimited { ttl_ms: u64 },
}

const EVENTS_CHANNEL_CAPACITY: usize = 1024;

/// A worker that processes jobs from a queue.
///
/// Use [`WorkerBuilder`] to create a worker, then call [`Worker::start`] with
/// an async handler function.
///
/// # Example
/// ```rust,no_run
/// use bullmq_rs::{WorkerBuilder, RedisConnection};
/// use serde::{Serialize, Deserialize};
///
/// #[derive(Serialize, Deserialize, Debug, Clone)]
/// struct MyJob { message: String }
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let worker = WorkerBuilder::new("my_queue")
///     .connection(RedisConnection::new("redis://127.0.0.1:6379"))
///     .concurrency(5)
///     .build::<MyJob>();
///
/// let handle = worker.start(|job| async move {
///     println!("Processing: {:?}", job.data);
///     Ok(())
/// }).await?;
///
/// // Later: graceful shutdown
/// handle.shutdown();
/// handle.wait().await?;
/// # Ok(())
/// # }
/// ```
pub struct Worker<T> {
    name: String,
    prefix: String,
    conn: RedisConnection,
    scripts: Arc<ScriptLoader>,
    options: WorkerOptions,
    on_completed: Option<CompletedCallback>,
    on_failed: Option<FailedCallback>,
    on_active: Option<ActiveCallback>,
    on_error: Option<ErrorCallback>,
    _phantom: PhantomData<T>,
}

/// Handle to a running worker, used for pause/resume and shutdown.
pub struct WorkerHandle {
    shutdown_tx: watch::Sender<bool>,
    paused_tx: watch::Sender<bool>,
    semaphore: Arc<Semaphore>,
    concurrency: usize,
    prefetched: Arc<std::sync::atomic::AtomicUsize>,
    cancellations: Cancellations,
    conn: redis::aio::ConnectionManager,
    limiter_key: String,
    events_tx: broadcast::Sender<WorkerEvent>,
    join_handle: tokio::task::JoinHandle<()>,
}

impl WorkerHandle {
    /// Subscribe to this worker's local [`WorkerEvent`] stream.
    ///
    /// Each call returns an independent receiver; every subscriber sees every
    /// event emitted after it subscribed. A slow receiver that lags behind
    /// the channel capacity misses the oldest events and gets
    /// [`tokio::sync::broadcast::error::RecvError::Lagged`] before catching
    /// up — emission never blocks the worker.
    pub fn subscribe(&self) -> broadcast::Receiver<WorkerEvent> {
        self.events_tx.subscribe()
    }

    /// Pause the worker: stop fetching new jobs from the queue.
    ///
    /// Jobs already fetched keep processing. If `do_not_wait_active` is
    /// `false`, this waits until all in-flight jobs have finished before
    /// returning (mirrors BullMQ's `worker.pause(doNotWaitActive)`).
    ///
    /// This is local to the worker and does not pause the queue itself —
    /// other workers keep processing. Use `Queue::pause` for global pause.
    pub async fn pause(&self, do_not_wait_active: bool) {
        let was_paused = self.paused_tx.send_replace(true);
        if !was_paused {
            let _ = self.events_tx.send(WorkerEvent::Paused);
        }

        if do_not_wait_active {
            return;
        }

        loop {
            let prefetched = self.prefetched.load(std::sync::atomic::Ordering::SeqCst);
            if prefetched == 0 && self.semaphore.available_permits() == self.concurrency {
                return;
            }
            if self.join_handle.is_finished() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Resume fetching jobs after a [`pause`](Self::pause).
    pub fn resume(&self) {
        let was_paused = self.paused_tx.send_replace(false);
        if was_paused {
            let _ = self.events_tx.send(WorkerEvent::Resumed);
        }
    }

    /// Whether the worker is currently paused.
    pub fn is_paused(&self) -> bool {
        *self.paused_tx.borrow()
    }

    /// Whether the worker is running (started and not shut down).
    /// A paused worker is still considered running.
    pub fn is_running(&self) -> bool {
        !*self.shutdown_tx.borrow() && !self.join_handle.is_finished()
    }

    /// Cancel an in-flight job, cooperatively first.
    ///
    /// Returns `true` when the job was being processed by this worker and the
    /// cancellation signal was delivered, `false` otherwise (unknown job id or
    /// already finished).
    ///
    /// The job's [`CancellationToken`] is triggered first: handlers started
    /// with [`Worker::start_with_signal`] can observe it (e.g. via
    /// `tokio::select!` on `token.cancelled()`) and return promptly — a
    /// returned `Err` follows the normal retry/fail path, an `Ok` completes
    /// the job. If the handler has not finished after a 5-second grace
    /// period (always the case for [`Worker::start`] handlers, which never
    /// see the token), its future is dropped at the next await point with no
    /// chance to clean up, and the job immediately goes through the normal
    /// failure path, as if the handler had returned an error ("job
    /// cancelled: …"): it is retried with backoff when attempts remain,
    /// otherwise moved to failed. `on_failed` and [`WorkerEvent::Failed`]
    /// fire as for any failure, after [`WorkerEvent::Cancelled`].
    ///
    /// Like Node's `worker.cancelJob()`, cancellation does not skip retries:
    /// a handler that wants a cancelled job to fail for good should return
    /// an error and the job should be created with `attempts: 1`.
    pub fn cancel_job(&self, job_id: &str) -> bool {
        let token = self
            .cancellations
            .lock()
            .expect("cancellations mutex poisoned")
            .remove(job_id);
        match token {
            Some(token) => {
                token.cancel();
                let _ = self.events_tx.send(WorkerEvent::Cancelled {
                    job_id: job_id.to_string(),
                });
                true
            }
            None => false,
        }
    }

    /// Overrides the rate limit to be active for the next jobs, with the same
    /// effect as [`Queue::rate_limit`](crate::Queue::rate_limit) (parity with
    /// Node `worker.rateLimit()`).
    pub async fn rate_limit(&self, duration: Duration) -> BullmqResult<()> {
        let mut conn = self.conn.clone();
        redis::cmd("SET")
            .arg(&self.limiter_key)
            .arg(crate::queue::MAX_SAFE_INTEGER)
            .arg("PX")
            .arg(duration.as_millis() as u64)
            .query_async::<()>(&mut conn)
            .await?;
        Ok(())
    }

    /// Signal the worker to stop after finishing current jobs.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Wait for the worker to fully stop.
    pub async fn wait(self) -> BullmqResult<()> {
        self.join_handle
            .await
            .map_err(|e| BullmqError::Other(format!("Worker task panicked: {}", e)))?;
        Ok(())
    }
}

/// Returns the current time as milliseconds since the Unix epoch.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

impl<T: Serialize + DeserializeOwned + Clone + Send + Sync + 'static> Worker<T> {
    /// Start processing jobs with the given async handler.
    ///
    /// The handler receives a `Job<T>` and must return a `Result<(), Box<dyn Error>>`.
    /// On success the job moves to completed; on error it is retried (if attempts
    /// remain) or moved to failed. Returning `Box::new(BullmqError::RateLimited)`
    /// moves the job back to wait without consuming an attempt (mirrors Node
    /// `Worker.RateLimitError()`).
    ///
    /// Returns a [`WorkerHandle`] that can be used to shut down the worker.
    pub async fn start<F, Fut>(self, handler: F) -> BullmqResult<WorkerHandle>
    where
        F: Fn(Job<T>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send,
    {
        self.start_with_signal(move |job, _signal| handler(job))
            .await
    }

    /// Start processing jobs with a handler that also receives a
    /// [`CancellationToken`] for cooperative cancellation.
    ///
    /// The token is cancelled by [`WorkerHandle::cancel_job`]; handlers can
    /// observe it (e.g. `tokio::select!` on `token.cancelled()`) and return
    /// early. A returned `Err` follows the normal retry/fail path; if the
    /// handler ignores the token, its future is dropped after a 5-second
    /// grace period (see [`WorkerHandle::cancel_job`]).
    pub async fn start_with_signal<F, Fut>(self, handler: F) -> BullmqResult<WorkerHandle>
    where
        F: Fn(Job<T>, CancellationToken) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send,
    {
        // Create two independent ConnectionManager instances.
        let blocking_conn = self
            .conn
            .get_manager_with_response_timeout(Some(BLOCKING_CONN_RESPONSE_TIMEOUT))
            .await?;
        let cmd_conn = self.conn.get_manager().await?;

        // Generate a unique worker token.
        let token = uuid::Uuid::new_v4().to_string();

        // Shared state for active job tracking (used by lock extender).
        let active_jobs: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));

        // Cancellation signals for in-flight jobs (used by cancel_job).
        let cancellations: Cancellations = Arc::new(std::sync::Mutex::new(HashMap::new()));

        let (events_tx, _) = broadcast::channel::<WorkerEvent>(EVENTS_CHANNEL_CAPACITY);

        // Shutdown channel.
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        // Pause channel and prefetched-jobs counter (jobs sitting in the
        // fast-path channel, already active in Redis but not yet picked up).
        let (paused_tx, paused_rx) = watch::channel(false);
        let prefetched = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // Epoch ms until which fetching is suspended after a manual
        // rate-limit (mirrors Node worker.limitUntil).
        let limit_until = Arc::new(std::sync::atomic::AtomicU64::new(0));

        let handler = Arc::new(handler);
        let semaphore = Arc::new(Semaphore::new(self.options.concurrency));
        let scripts = self.scripts.clone();
        let name = self.name.clone();
        let prefix = self.prefix.clone();
        let on_completed = self.on_completed.clone();
        let on_failed = self.on_failed.clone();
        let on_active = self.on_active.clone();
        let on_error = self.on_error.clone();
        let max_metrics_size = self.options.metrics.as_ref().map(|m| m.max_data_points);
        let lock_duration_ms = self.options.lock_duration.as_millis() as u64;
        let limiter = self.options.limiter;
        let stalled_interval = self.options.stalled_interval;
        let max_stalled_count = self.options.max_stalled_count;
        let skip_stalled_check = self.options.skip_stalled_check;
        let concurrency = self.options.concurrency;

        // Channel for fast-path: moveToFinished can return the next job.
        // Capacity matches concurrency so concurrent handler completions don't drop prefetched jobs.
        let (next_job_tx, next_job_rx) =
            tokio::sync::mpsc::channel::<move_to_active::MoveToActiveResult>(concurrency);
        let next_job_rx = Arc::new(Mutex::new(next_job_rx));

        let semaphore_handle = semaphore.clone();
        let prefetched_handle = prefetched.clone();
        let cancellations_handle = cancellations.clone();
        let handle_conn = cmd_conn.clone();
        let limiter_key = format!("{}:{}:limiter", prefix, name);
        let handle_events_tx = events_tx.clone();

        let join_handle = tokio::spawn({
            let scripts = scripts.clone();
            let name = name.clone();
            let prefix = prefix.clone();
            let token = token.clone();
            let active_jobs = active_jobs.clone();
            let cancellations = cancellations.clone();
            let events_tx = events_tx.clone();
            let shutdown_rx_main = shutdown_rx.clone();
            let paused_rx_main = paused_rx.clone();
            let prefetched = prefetched.clone();
            let limit_until = limit_until.clone();

            // Spawn the lock extender background task.
            let lock_extender_handle = {
                let scripts = scripts.clone();
                let name = name.clone();
                let prefix = prefix.clone();
                let token = token.clone();
                let active_jobs = active_jobs.clone();
                let mut shutdown_rx = shutdown_rx.clone();
                let mut cmd_conn = cmd_conn.clone();
                let extend_interval = Duration::from_millis(lock_duration_ms / 2);

                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = tokio::time::sleep(extend_interval) => {},
                            _ = shutdown_rx.changed() => break,
                        }

                        let job_ids: Vec<String> = {
                            let set = active_jobs.lock().await;
                            set.iter().cloned().collect()
                        };

                        for job_id in &job_ids {
                            if let Err(e) = extend_lock::extend_lock(
                                &scripts,
                                &mut cmd_conn,
                                &prefix,
                                &name,
                                job_id,
                                &token,
                                lock_duration_ms,
                            )
                            .await
                            {
                                match e {
                                    BullmqError::LockMismatch => {
                                        tracing::warn!(
                                            "Lock mismatch extending lock for job {}, it may have been stalled",
                                            job_id
                                        );
                                    }
                                    _ => {
                                        tracing::warn!(
                                            "Error extending lock for job {}: {}",
                                            job_id,
                                            e
                                        );
                                    }
                                }
                            }
                        }
                    }
                    tracing::debug!("Lock extender stopped");
                })
            };

            // Spawn the stalled job checker background task.
            let stalled_checker_handle = if !skip_stalled_check {
                let scripts = scripts.clone();
                let name = name.clone();
                let prefix = prefix.clone();
                let mut shutdown_rx = shutdown_rx.clone();
                let mut cmd_conn = cmd_conn.clone();

                Some(tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = tokio::time::sleep(stalled_interval) => {},
                            _ = shutdown_rx.changed() => break,
                        }

                        let timestamp = now_ms();
                        match move_stalled_jobs_to_wait::move_stalled_jobs_to_wait(
                            &scripts,
                            &mut cmd_conn,
                            &prefix,
                            &name,
                            max_stalled_count,
                            stalled_interval.as_millis() as u64,
                            timestamp,
                            DEFAULT_MAX_EVENTS,
                        )
                        .await
                        {
                            Ok(result) => {
                                if result.stalled > 0 || result.failed > 0 {
                                    tracing::info!(
                                        "Stalled jobs check: {} recovered, {} failed",
                                        result.stalled,
                                        result.failed
                                    );
                                }
                            }
                            Err(e) => {
                                tracing::warn!("Error checking stalled jobs: {}", e);
                            }
                        }
                    }
                    tracing::debug!("Stalled job checker stopped");
                }))
            } else {
                None
            };

            async move {
                let mut shutdown_rx = shutdown_rx_main;
                let mut paused_rx = paused_rx_main;
                let mut blocking_conn = blocking_conn;
                let mut cmd_conn = cmd_conn;
                let mut was_drained = false;
                let marker_key = format!("{}:{}:marker", prefix, name);

                // Bootstrap: add a marker so BZPOPMIN picks up pre-existing jobs.
                // Idempotent — if "0" already exists, score is unchanged.
                let _: redis::RedisResult<i64> = redis::cmd("ZADD")
                    .arg(&marker_key)
                    .arg(0i64)
                    .arg("0")
                    .query_async(&mut cmd_conn)
                    .await;

                loop {
                    // Check for shutdown.
                    if *shutdown_rx.borrow() {
                        break;
                    }

                    // Concurrency slot reserved by the fetch path before it
                    // claims a job; consumed by the spawn below. Dropping it
                    // (any `continue`) releases the slot.
                    let mut fetch_permit: Option<tokio::sync::OwnedSemaphorePermit> = None;

                    // Check fast-path channel first (next job from moveToFinished).
                    let fast_path_result = {
                        let mut rx = next_job_rx.lock().await;
                        rx.try_recv().ok()
                    };
                    if fast_path_result.is_some() {
                        prefetched.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    }

                    let move_result = if let Some(result) = fast_path_result {
                        // We got a job from the fast-path channel. Process it even
                        // when paused: it is already active and locked in Redis.
                        Some(result)
                    } else if *paused_rx.borrow() {
                        // Paused: do not fetch new jobs; wait for resume or shutdown.
                        tokio::select! {
                            _ = paused_rx.changed() => {},
                            _ = shutdown_rx.changed() => {},
                        }
                        continue;
                    } else {
                        // Honor a manual rate limit before fetching.
                        let limited_until = limit_until.load(std::sync::atomic::Ordering::SeqCst);
                        let now = now_ms();
                        if limited_until > now {
                            let wait_ms = (limited_until - now).min(30_000);
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {},
                                _ = shutdown_rx.changed() => break,
                            }
                            continue;
                        }

                        // Reserve a concurrency slot BEFORE fetching. Claiming
                        // a job (moveToActive) locks it in Redis, but lock
                        // renewal only starts once the job task is spawned:
                        // claiming first and then blocking on the semaphore
                        // left the claimed job's lock to expire while it waited
                        // for a permit, so the stalled checker re-queued it and
                        // the job ran twice. Permit-first means a claimed job
                        // always starts immediately, and a saturated worker
                        // leaves markers for other workers instead of consuming
                        // them.
                        fetch_permit = Some(tokio::select! {
                            p = semaphore.clone().acquire_owned() => {
                                match p {
                                    Ok(permit) => permit,
                                    Err(_) => break, // Semaphore closed
                                }
                            },
                            _ = shutdown_rx.changed() => break,
                        });

                        // BZPOPMIN on the marker key with 5-second timeout.
                        let bzpopmin_result: redis::RedisResult<redis::Value> =
                            redis::cmd("BZPOPMIN")
                                .arg(&marker_key)
                                .arg(MARKER_BLOCK_TIMEOUT.as_secs_f64())
                                .query_async(&mut blocking_conn)
                                .await;

                        // Parse BZPOPMIN response manually:
                        // - Nil or empty array = timeout
                        // - Array of [key, member, score] = got a marker
                        let parsed = match &bzpopmin_result {
                            Ok(redis::Value::Array(items)) if items.len() >= 3 => {
                                let member = match &items[1] {
                                    redis::Value::BulkString(b) => {
                                        String::from_utf8_lossy(b).to_string()
                                    }
                                    redis::Value::SimpleString(s) => s.clone(),
                                    _ => String::new(),
                                };
                                let score = match &items[2] {
                                    redis::Value::BulkString(b) => {
                                        String::from_utf8_lossy(b).parse::<f64>().unwrap_or(0.0)
                                    }
                                    redis::Value::Double(f) => *f,
                                    redis::Value::Int(i) => *i as f64,
                                    _ => 0.0,
                                };
                                Some((member, score))
                            }
                            Ok(redis::Value::Nil) | Ok(redis::Value::Array(_)) => None,
                            Ok(_) => None,
                            Err(_) => None,
                        };

                        // Check if the original result was a real error (not a timeout)
                        if let Err(ref e) = bzpopmin_result {
                            if !is_bzpopmin_timeout(e) {
                                tracing::warn!("BZPOPMIN error: {}, retrying after delay", e);
                                if let Some(ref cb) = on_error {
                                    cb(&BullmqError::Other(format!("BZPOPMIN error: {}", e)));
                                }
                                if events_tx.receiver_count() > 0 {
                                    let _ = events_tx.send(WorkerEvent::Error {
                                        message: format!("BZPOPMIN error: {}", e),
                                    });
                                }
                                tokio::select! {
                                    _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                                    _ = shutdown_rx.changed() => break,
                                }
                                continue;
                            }
                        }

                        match parsed {
                            Some((member, score)) => {
                                if member == "0" {
                                    // Score 0 means a job is available: call moveToActive.
                                    let timestamp = now_ms();
                                    match move_to_active::move_to_active(
                                        &scripts,
                                        &mut cmd_conn,
                                        &prefix,
                                        &name,
                                        &token,
                                        lock_duration_ms,
                                        timestamp,
                                        DEFAULT_MAX_EVENTS,
                                        limiter.as_ref(),
                                    )
                                    .await
                                    {
                                        Ok(result) => {
                                            if result.job_id.is_some()
                                                || result.rate_limit_ttl.is_some()
                                            {
                                                Some(result)
                                            } else {
                                                None
                                            }
                                        }
                                        Err(e) => {
                                            tracing::warn!("moveToActive error: {}", e);
                                            if let Some(ref cb) = on_error {
                                                cb(&e);
                                            }
                                            if events_tx.receiver_count() > 0 {
                                                let _ = events_tx.send(WorkerEvent::Error {
                                                    message: format!("moveToActive error: {}", e),
                                                });
                                            }
                                            None
                                        }
                                    }
                                } else if member == "1" {
                                    // Score is a timestamp for a delayed job.
                                    // Sleep until that time, then call moveToActive (which promotes delayed jobs).
                                    let now = now_ms();
                                    let target = score as u64;
                                    if target > now {
                                        let wait_ms = (target - now).min(5_000);
                                        tokio::select! {
                                            _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {},
                                            _ = shutdown_rx.changed() => break,
                                        }
                                    }
                                    // After sleeping, call moveToActive to promote and fetch delayed jobs
                                    let timestamp = now_ms();
                                    match move_to_active::move_to_active(
                                        &scripts,
                                        &mut cmd_conn,
                                        &prefix,
                                        &name,
                                        &token,
                                        lock_duration_ms,
                                        timestamp,
                                        DEFAULT_MAX_EVENTS,
                                        limiter.as_ref(),
                                    )
                                    .await
                                    {
                                        Ok(result)
                                            if result.job_id.is_some()
                                                || result.rate_limit_ttl.is_some() =>
                                        {
                                            Some(result)
                                        }
                                        Ok(_) => {
                                            continue;
                                        }
                                        Err(e) => {
                                            tracing::warn!("moveToActive error after delay: {}", e);
                                            if let Some(ref cb) = on_error {
                                                cb(&e);
                                            }
                                            if events_tx.receiver_count() > 0 {
                                                let _ = events_tx.send(WorkerEvent::Error {
                                                    message: format!(
                                                        "moveToActive error after delay: {}",
                                                        e
                                                    ),
                                                });
                                            }
                                            continue;
                                        }
                                    }
                                } else {
                                    // Unknown marker member, treat as a regular job marker.
                                    // Call moveToActive just in case.
                                    let timestamp = now_ms();
                                    match move_to_active::move_to_active(
                                        &scripts,
                                        &mut cmd_conn,
                                        &prefix,
                                        &name,
                                        &token,
                                        lock_duration_ms,
                                        timestamp,
                                        DEFAULT_MAX_EVENTS,
                                        limiter.as_ref(),
                                    )
                                    .await
                                    {
                                        Ok(result)
                                            if result.job_id.is_some()
                                                || result.rate_limit_ttl.is_some() =>
                                        {
                                            Some(result)
                                        }
                                        Ok(_) => None,
                                        Err(e) => {
                                            tracing::warn!("moveToActive error: {}", e);
                                            if let Some(ref cb) = on_error {
                                                cb(&e);
                                            }
                                            if events_tx.receiver_count() > 0 {
                                                let _ = events_tx.send(WorkerEvent::Error {
                                                    message: format!("moveToActive error: {}", e),
                                                });
                                            }
                                            None
                                        }
                                    }
                                }
                            }
                            None => {
                                // Timeout — try moveToActive as recovery.
                                // Handles lost markers (Redis failover, manual deletion, etc.)
                                let timestamp = now_ms();
                                match move_to_active::move_to_active(
                                    &scripts,
                                    &mut cmd_conn,
                                    &prefix,
                                    &name,
                                    &token,
                                    lock_duration_ms,
                                    timestamp,
                                    DEFAULT_MAX_EVENTS,
                                    limiter.as_ref(),
                                )
                                .await
                                {
                                    Ok(result)
                                        if result.job_id.is_some()
                                            || result.rate_limit_ttl.is_some() =>
                                    {
                                        Some(result)
                                    }
                                    Ok(_) => {
                                        if !was_drained {
                                            was_drained = true;
                                            let _ = events_tx.send(WorkerEvent::Drained);
                                        }
                                        continue;
                                    }
                                    Err(e) => {
                                        tracing::debug!("moveToActive recovery check: {}", e);
                                        continue;
                                    }
                                }
                            }
                        }
                    };

                    // If we have a job result from moveToActive, process it.
                    if let Some(result) = move_result {
                        if let Some(ttl) = result.rate_limit_ttl {
                            // No job was claimed; free the slot before sleeping.
                            drop(fetch_permit.take());
                            let _ = events_tx.send(WorkerEvent::RateLimited { ttl_ms: ttl });
                            // Rate limited: sleep until the limiter window expires
                            // (bounded; the next moveToActive re-checks the TTL).
                            let wait_ms = ttl.clamp(10, 30_000);
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {},
                                _ = shutdown_rx.changed() => break,
                            }
                            // BZPOPMIN consumed the marker while the queue was
                            // limited; restore it so waiting jobs are picked up
                            // immediately instead of after the block timeout.
                            let _: redis::RedisResult<i64> = redis::cmd("ZADD")
                                .arg(&marker_key)
                                .arg(0i64)
                                .arg("0")
                                .query_async(&mut cmd_conn)
                                .await;
                            continue;
                        }
                        if let Some(job_id) = result.job_id {
                            was_drained = false;
                            // Deserialize the job from the hash data returned by moveToActive.
                            let mut job: Job<T> =
                                match Job::from_redis_hash(&job_id, &result.job_data) {
                                    Ok(j) => j,
                                    Err(e) => {
                                        tracing::error!(
                                            "Failed to deserialize job {}: {}",
                                            job_id,
                                            e
                                        );
                                        // A prefetched job was registered for
                                        // lock renewal at claim time; unregister
                                        // it so its lock can expire and the
                                        // stalled checker can recover it.
                                        // (No-op for fetch-path jobs.)
                                        {
                                            let mut set = active_jobs.lock().await;
                                            set.remove(&job_id);
                                        }
                                        continue;
                                    }
                                };

                            // Inject connection context, lock token, and active state
                            // for active-handle methods.
                            job.ctx = Some(Arc::new(JobContext {
                                conn: cmd_conn.clone(),
                                scripts: scripts.clone(),
                                prefix: prefix.clone(),
                                queue_name: name.clone(),
                            }));
                            job.lock_token = Some(token.clone());
                            job.state = crate::types::JobState::Active;

                            // The fetch path reserved its slot before claiming.
                            // Fast-path (prefetched) jobs arrive without one and
                            // may block here at the concurrency limit: that is
                            // safe because they were registered in active_jobs
                            // when prefetched, so their lock keeps being renewed
                            // while they wait.
                            let permit = match fetch_permit.take() {
                                Some(permit) => permit,
                                None => tokio::select! {
                                    p = semaphore.clone().acquire_owned() => {
                                        match p {
                                            Ok(permit) => permit,
                                            Err(_) => break, // Semaphore closed
                                        }
                                    },
                                    _ = shutdown_rx.changed() => break,
                                },
                            };

                            // Spawn the job processing task.
                            let handler = handler.clone();
                            let scripts = scripts.clone();
                            let mut task_conn = cmd_conn.clone();
                            let task_prefix = prefix.clone();
                            let task_name = name.clone();
                            let task_token = token.clone();
                            let on_completed = on_completed.clone();
                            let on_failed = on_failed.clone();
                            let on_active = on_active.clone();
                            let active_jobs = active_jobs.clone();
                            let next_job_tx = next_job_tx.clone();
                            let task_lock_duration = lock_duration_ms;
                            let task_paused_rx = paused_rx.clone();
                            let task_prefetched = prefetched.clone();
                            let task_cancellations = cancellations.clone();
                            let task_limit_until = limit_until.clone();
                            let task_events_tx = events_tx.clone();

                            tokio::spawn(async move {
                                let _permit = permit;
                                let job_id = job.id.clone();

                                // Register job ID in active_jobs set.
                                {
                                    let mut set = active_jobs.lock().await;
                                    set.insert(job_id.clone());
                                }

                                // Invoke on_active callback.
                                if on_active.is_some() || task_events_tx.receiver_count() > 0 {
                                    if let Ok(val_job) = convert_job_to_value(&job) {
                                        if let Some(ref cb) = on_active {
                                            cb(&val_job);
                                        }
                                        let _ = task_events_tx
                                            .send(WorkerEvent::Active { job: val_job });
                                    }
                                }

                                // Run the user handler, racing it against a
                                // cancellation token (see WorkerHandle::cancel_job).
                                // On cancellation the handler gets a grace
                                // period to exit cooperatively before its
                                // future is dropped.
                                let cancel_token = CancellationToken::new();
                                task_cancellations
                                    .lock()
                                    .expect("cancellations mutex poisoned")
                                    .insert(job_id.clone(), cancel_token.clone());

                                let handler_fut = handler(job.clone(), cancel_token.clone());
                                tokio::pin!(handler_fut);
                                let handler_outcome = tokio::select! {
                                    res = &mut handler_fut => Some(res),
                                    _ = cancel_token.cancelled() => {
                                        tokio::time::timeout(CANCEL_GRACE_PERIOD, &mut handler_fut)
                                            .await
                                            .ok()
                                    }
                                };

                                task_cancellations
                                    .lock()
                                    .expect("cancellations mutex poisoned")
                                    .remove(&job_id);

                                // A cancelled handler that did not exit within
                                // the grace period has been dropped: finish the
                                // job right away through the normal failure path
                                // (retry or fail), as if the handler had returned
                                // an error, instead of leaving it in active until
                                // the stalled checker recovers it. The job is
                                // still locked by this worker at this point.
                                let handler_outcome = handler_outcome.unwrap_or_else(|| {
                                    tracing::warn!(
                                        "Job {} cancelled and not stopped within {:?}, failing it",
                                        job_id,
                                        CANCEL_GRACE_PERIOD
                                    );
                                    Err(Box::new(BullmqError::Other(format!(
                                        "job cancelled: handler did not stop within the {}s grace period",
                                        CANCEL_GRACE_PERIOD.as_secs()
                                    ))) as Box<dyn std::error::Error + Send + Sync>)
                                });

                                match handler_outcome {
                                    Ok(()) => {
                                        // Success: call moveToFinished(completed).
                                        // Skip fetchNext while paused so the pause settles
                                        // instead of prefetching more work.
                                        let timestamp = now_ms();
                                        let attempts = job.attempts_made + 1;
                                        let fetch_next = !*task_paused_rx.borrow();

                                        match move_to_finished::move_to_finished(
                                            &scripts,
                                            &mut task_conn,
                                            &task_prefix,
                                            &task_name,
                                            &job_id,
                                            &task_token,
                                            timestamp,
                                            "{}", // return value (empty JSON object)
                                            "completed",
                                            DEFAULT_MAX_EVENTS,
                                            fetch_next,
                                            task_lock_duration,
                                            attempts,
                                            limiter.as_ref(),
                                            max_metrics_size,
                                        )
                                        .await
                                        {
                                            Ok(
                                                move_to_finished::MoveToFinishedResult::NextJob(
                                                    next,
                                                ),
                                            ) => {
                                                // Fast-path: send next job via channel.
                                                if let Some(next_id) = next.job_id.clone() {
                                                    // The prefetched job is already
                                                    // claimed and locked in Redis, but
                                                    // it may wait in the channel longer
                                                    // than lock_duration before the main
                                                    // loop gets a permit. Register it
                                                    // for lock renewal now, before it
                                                    // is spawned.
                                                    {
                                                        let mut set = active_jobs.lock().await;
                                                        set.insert(next_id.clone());
                                                    }
                                                    task_prefetched.fetch_add(
                                                        1,
                                                        std::sync::atomic::Ordering::SeqCst,
                                                    );
                                                    if let Err(e) = next_job_tx.try_send(next) {
                                                        task_prefetched.fetch_sub(
                                                            1,
                                                            std::sync::atomic::Ordering::SeqCst,
                                                        );
                                                        {
                                                            let mut set = active_jobs.lock().await;
                                                            set.remove(&next_id);
                                                        }
                                                        tracing::warn!(
                                                            "Fast-path channel full, prefetched job will be recovered via stalled check: {:?}",
                                                            e.into_inner().job_id
                                                        );
                                                    }
                                                }
                                            }
                                            Ok(move_to_finished::MoveToFinishedResult::Done) => {}
                                            Err(BullmqError::LockMismatch) => {
                                                tracing::warn!(
                                                    "Lock mismatch finishing job {} (completed) - job may have been stalled",
                                                    job_id
                                                );
                                            }
                                            Err(e) => {
                                                tracing::error!(
                                                    "Error moving job {} to completed: {}",
                                                    job_id,
                                                    e
                                                );
                                            }
                                        }

                                        if job.repeat_job_key.is_some() {
                                            if let Err(e) = schedule_next_repeatable_job(
                                                &scripts,
                                                &mut task_conn,
                                                &task_prefix,
                                                &task_name,
                                                &job,
                                            )
                                            .await
                                            {
                                                tracing::warn!(
                                                    "Failed to schedule next repeatable iteration for job {}: {}",
                                                    job_id,
                                                    e
                                                );
                                            }
                                        }

                                        // Invoke on_completed callback.
                                        if on_completed.is_some()
                                            || task_events_tx.receiver_count() > 0
                                        {
                                            if let Ok(val_job) = convert_job_to_value(&job) {
                                                if let Some(ref cb) = on_completed {
                                                    cb(&val_job);
                                                }
                                                let _ = task_events_tx
                                                    .send(WorkerEvent::Completed { job: val_job });
                                            }
                                        }

                                        tracing::debug!("Job {} completed", job_id);
                                    }
                                    Err(err)
                                        if err
                                            .downcast_ref::<BullmqError>()
                                            .map(|e| matches!(e, BullmqError::RateLimited))
                                            .unwrap_or(false) =>
                                    {
                                        // Manual rate-limit: move the job back to
                                        // wait without consuming an attempt and
                                        // suspend fetching for the limiter TTL
                                        // (mirrors Node moveLimitedBackToWait).
                                        match move_job_from_active_to_wait::move_job_from_active_to_wait(
                                            &scripts,
                                            &mut task_conn,
                                            &task_prefix,
                                            &task_name,
                                            &job_id,
                                            &task_token,
                                        )
                                        .await
                                        {
                                            Ok(ttl) => {
                                                if ttl > 0 {
                                                    task_limit_until.store(
                                                        now_ms() + ttl,
                                                        std::sync::atomic::Ordering::SeqCst,
                                                    );
                                                }
                                                tracing::debug!(
                                                    "Job {} manually rate limited, moved back to wait (limiter ttl {} ms)",
                                                    job_id,
                                                    ttl
                                                );
                                            }
                                            Err(e) => {
                                                tracing::error!(
                                                    "Error moving rate-limited job {} back to wait: {}",
                                                    job_id,
                                                    e
                                                );
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        let new_attempts = job.attempts_made + 1;
                                        let max_attempts = job.opts.attempts.unwrap_or(1);

                                        if new_attempts < max_attempts {
                                            // Retries remaining: call moveToDelayed with backoff.
                                            let backoff_delay = job
                                                .opts
                                                .backoff
                                                .as_ref()
                                                .map(|b| b.delay_for_attempt(job.attempts_made))
                                                .unwrap_or(Duration::from_secs(1));

                                            let timestamp = now_ms();
                                            let delayed_timestamp =
                                                timestamp + backoff_delay.as_millis() as u64;

                                            match move_to_delayed::move_to_delayed(
                                                &scripts,
                                                &mut task_conn,
                                                &task_prefix,
                                                &task_name,
                                                &job_id,
                                                &task_token,
                                                timestamp,
                                                delayed_timestamp,
                                                DEFAULT_MAX_EVENTS,
                                                new_attempts,
                                            )
                                            .await
                                            {
                                                Ok(()) => {
                                                    tracing::warn!(
                                                        "Job {} failed (attempt {}/{}), retrying in {:?}: {}",
                                                        job_id,
                                                        new_attempts,
                                                        max_attempts,
                                                        backoff_delay,
                                                        err
                                                    );
                                                }
                                                Err(BullmqError::LockMismatch) => {
                                                    tracing::warn!(
                                                        "Lock mismatch moving job {} to delayed - job may have been stalled",
                                                        job_id
                                                    );
                                                }
                                                Err(e) => {
                                                    tracing::error!(
                                                        "Error moving job {} to delayed: {}",
                                                        job_id,
                                                        e
                                                    );
                                                }
                                            }

                                            // Invoke on_failed callback even for retries.
                                            if on_failed.is_some()
                                                || task_events_tx.receiver_count() > 0
                                            {
                                                if let Ok(val_job) = convert_job_to_value(&job) {
                                                    if let Some(ref cb) = on_failed {
                                                        let bullmq_err =
                                                            BullmqError::Other(err.to_string());
                                                        cb(&val_job, &bullmq_err);
                                                    }
                                                    let _ =
                                                        task_events_tx.send(WorkerEvent::Failed {
                                                            job: val_job,
                                                            reason: err.to_string(),
                                                        });
                                                }
                                            }
                                        } else {
                                            // No retries left: call moveToFinished(failed).
                                            let timestamp = now_ms();
                                            let failed_reason = err.to_string();

                                            match move_to_finished::move_to_finished(
                                                &scripts,
                                                &mut task_conn,
                                                &task_prefix,
                                                &task_name,
                                                &job_id,
                                                &task_token,
                                                timestamp,
                                                &failed_reason,
                                                "failed",
                                                DEFAULT_MAX_EVENTS,
                                                false, // don't fetch next on failure
                                                task_lock_duration,
                                                new_attempts,
                                                limiter.as_ref(),
                                                max_metrics_size,
                                            )
                                            .await
                                            {
                                                Ok(_) => {}
                                                Err(BullmqError::LockMismatch) => {
                                                    tracing::warn!(
                                                        "Lock mismatch finishing job {} (failed) - job may have been stalled",
                                                        job_id
                                                    );
                                                }
                                                Err(e) => {
                                                    tracing::error!(
                                                        "Error moving job {} to failed: {}",
                                                        job_id,
                                                        e
                                                    );
                                                }
                                            }

                                            if job.repeat_job_key.is_some() {
                                                if let Err(e) = schedule_next_repeatable_job(
                                                    &scripts,
                                                    &mut task_conn,
                                                    &task_prefix,
                                                    &task_name,
                                                    &job,
                                                )
                                                .await
                                                {
                                                    tracing::warn!(
                                                        "Failed to schedule next repeatable iteration for job {}: {}",
                                                        job_id,
                                                        e
                                                    );
                                                }
                                            }

                                            // Invoke on_failed callback.
                                            if on_failed.is_some()
                                                || task_events_tx.receiver_count() > 0
                                            {
                                                if let Ok(val_job) = convert_job_to_value(&job) {
                                                    if let Some(ref cb) = on_failed {
                                                        let bullmq_err =
                                                            BullmqError::Other(err.to_string());
                                                        cb(&val_job, &bullmq_err);
                                                    }
                                                    let _ =
                                                        task_events_tx.send(WorkerEvent::Failed {
                                                            job: val_job,
                                                            reason: err.to_string(),
                                                        });
                                                }
                                            }

                                            tracing::error!(
                                                "Job {} permanently failed after {} attempts: {}",
                                                job_id,
                                                new_attempts,
                                                err
                                            );
                                        }
                                    }
                                }

                                // Unregister job ID from active_jobs.
                                {
                                    let mut set = active_jobs.lock().await;
                                    set.remove(&job_id);
                                }
                            });
                        }
                    }
                }

                // Graceful shutdown: wait for all in-flight jobs by acquiring all permits.
                tracing::info!(
                    "Worker '{}' shutting down, waiting for in-flight jobs...",
                    name
                );
                let _ = semaphore.acquire_many(concurrency as u32).await;
                tracing::info!("Worker '{}' shut down", name);

                // Stop background tasks.
                lock_extender_handle.abort();
                if let Some(handle) = stalled_checker_handle {
                    handle.abort();
                }
            }
        });

        Ok(WorkerHandle {
            shutdown_tx,
            paused_tx,
            semaphore: semaphore_handle,
            concurrency,
            prefetched: prefetched_handle,
            cancellations: cancellations_handle,
            conn: handle_conn,
            limiter_key,
            events_tx: handle_events_tx,
            join_handle,
        })
    }
}

/// Schedule the next iteration of a job scheduler after one of its jobs
/// finished, mirroring Node BullMQ's `JobScheduler.upsertJobScheduler` with
/// `override: false` and `producerId` set to the finished job's id (the Lua
/// script is a no-op when the scheduler was removed, the producer is stale,
/// or the next iteration already exists).
async fn schedule_next_repeatable_job<T: Serialize>(
    scripts: &ScriptLoader,
    conn: &mut redis::aio::ConnectionManager,
    prefix: &str,
    queue_name: &str,
    job: &Job<T>,
) -> BullmqResult<()> {
    let Some(scheduler_id) = job.repeat_job_key.as_deref() else {
        return Ok(());
    };

    // Only v5 job schedulers (storeJobScheduler) write the 'ic' field; this
    // filters out legacy repeatable keys, which are not supported here.
    let scheduler_key = format!("{}:{}:repeat:{}", prefix, queue_name, scheduler_id);
    let is_scheduler: bool = redis::cmd("HEXISTS")
        .arg(&scheduler_key)
        .arg("ic")
        .query_async(conn)
        .await?;
    if !is_scheduler {
        return Ok(());
    }

    let Some(repeat) = job.opts.repeat.clone() else {
        return Ok(());
    };

    let iteration_count = repeat.count.map(|c| c + 1).unwrap_or(1);
    if let Some(limit) = repeat.limit {
        if iteration_count > limit {
            return Ok(());
        }
    }

    let mut now = now_ms();
    if let Some(end_date) = repeat.end_date {
        if now > end_date {
            return Ok(());
        }
    }
    let prev_millis = job.opts.prev_millis.unwrap_or(0);
    if prev_millis > now {
        now = prev_millis;
    }

    let next_millis = match &repeat.pattern {
        Some(pattern) => match crate::repeat::next_pattern_millis(now, &repeat, pattern)? {
            Some(next) => next.max(now),
            None => return Ok(()),
        },
        // The Lua script computes nextMillis itself in 'every' mode.
        None if repeat.every.is_some() => 0,
        None => return Ok(()),
    };

    let merged_opts = crate::repeat::build_iteration_opts(
        &job.opts,
        &repeat,
        scheduler_id,
        iteration_count,
        repeat.pattern.as_ref().map(|_| next_millis),
    );

    let template_data = serde_json::to_string(&job.data)?;
    let delayed_opts = serde_json::to_string(&merged_opts)?;

    update_job_scheduler::update_job_scheduler(
        scripts,
        conn,
        prefix,
        queue_name,
        scheduler_id,
        next_millis,
        &template_data,
        &delayed_opts,
        now_ms(),
        &job.id,
    )
    .await?;
    Ok(())
}

fn is_bzpopmin_timeout(error: &redis::RedisError) -> bool {
    let msg = error.to_string();
    msg.contains("timed out") || msg.contains("response was nil") || msg.contains("not compatible")
}

/// Convert a `Job<T>` to `Job<serde_json::Value>` for type-erased callbacks.
fn convert_job_to_value<T: Serialize>(job: &Job<T>) -> BullmqResult<Job<serde_json::Value>> {
    let value = serde_json::to_value(&job.data)?;
    Ok(Job {
        id: job.id.clone(),
        name: job.name.clone(),
        data: value,
        state: job.state,
        opts: job.opts.clone(),
        timestamp: job.timestamp,
        priority: job.priority,
        delay: job.delay,
        attempts_made: job.attempts_made,
        attempts_started: job.attempts_started,
        progress: job.progress.clone(),
        processed_on: job.processed_on,
        finished_on: job.finished_on,
        failed_reason: job.failed_reason.clone(),
        stacktrace: job.stacktrace.clone(),
        return_value: job.return_value.clone(),
        processed_by: job.processed_by.clone(),
        repeat_job_key: job.repeat_job_key.clone(),
        ctx: None,
        lock_token: None,
    })
}

/// Builder for creating a [`Worker`].
pub struct WorkerBuilder {
    name: String,
    connection: RedisConnection,
    prefix: String,
    options: WorkerOptions,
    on_completed: Option<CompletedCallback>,
    on_failed: Option<FailedCallback>,
    on_active: Option<ActiveCallback>,
    on_error: Option<ErrorCallback>,
}

impl WorkerBuilder {
    /// Create a new worker builder for the given queue name.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            connection: RedisConnection::default(),
            prefix: "bull".to_string(),
            options: WorkerOptions::default(),
            on_completed: None,
            on_failed: None,
            on_active: None,
            on_error: None,
        }
    }

    /// Set the Redis connection configuration.
    pub fn connection(mut self, conn: RedisConnection) -> Self {
        self.connection = conn;
        self
    }

    /// Set a custom key prefix (default: "bull").
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self
    }

    /// Set the number of jobs to process concurrently (default: 1).
    pub fn concurrency(mut self, n: usize) -> Self {
        self.options.concurrency = n.max(1);
        self
    }

    /// Set the duration a job lock is held before it can be considered stalled (default: 30s).
    pub fn lock_duration(mut self, d: Duration) -> Self {
        self.options.lock_duration = d;
        self
    }

    /// Set how often to check for stalled jobs (default: 30s).
    pub fn stalled_interval(mut self, d: Duration) -> Self {
        self.options.stalled_interval = d;
        self
    }

    /// Set the maximum number of times a job can be recovered from stalled state (default: 1).
    pub fn max_stalled_count(mut self, n: u32) -> Self {
        self.options.max_stalled_count = n;
        self
    }

    /// Set whether to skip the stalled-job check entirely (default: false).
    pub fn skip_stalled_check(mut self, skip: bool) -> Self {
        self.options.skip_stalled_check = skip;
        self
    }

    /// Set the rate limiter: process at most `max` jobs per `duration` window
    /// (default: no limit). The limit is shared across all workers of the queue,
    /// including Node.js BullMQ workers.
    pub fn limiter(mut self, limiter: RateLimiterOptions) -> Self {
        self.options.limiter = Some(limiter);
        self
    }

    /// Enable per-minute metrics collection for finished jobs
    /// (default: disabled). Read back with `Queue::get_metrics`.
    pub fn metrics(mut self, metrics: MetricsOptions) -> Self {
        self.options.metrics = Some(metrics);
        self
    }

    /// Set a callback invoked when a job completes successfully.
    pub fn on_completed<F>(mut self, f: F) -> Self
    where
        F: Fn(&Job<serde_json::Value>) + Send + Sync + 'static,
    {
        self.on_completed = Some(Arc::new(f));
        self
    }

    /// Set a callback invoked when a job permanently fails.
    pub fn on_failed<F>(mut self, f: F) -> Self
    where
        F: Fn(&Job<serde_json::Value>, &BullmqError) + Send + Sync + 'static,
    {
        self.on_failed = Some(Arc::new(f));
        self
    }

    /// Set a callback invoked when a job starts processing.
    pub fn on_active<F>(mut self, f: F) -> Self
    where
        F: Fn(&Job<serde_json::Value>) + Send + Sync + 'static,
    {
        self.on_active = Some(Arc::new(f));
        self
    }

    /// Set a callback invoked on internal worker errors (fetch loop failures).
    pub fn on_error<F>(mut self, f: F) -> Self
    where
        F: Fn(&BullmqError) + Send + Sync + 'static,
    {
        self.on_error = Some(Arc::new(f));
        self
    }

    /// Build the worker.
    ///
    /// Does not establish any Redis connections yet -- connections are created
    /// lazily when [`Worker::start`] is called.
    pub fn build<T: Serialize + DeserializeOwned + Send + Sync + 'static>(self) -> Worker<T> {
        let scripts = Arc::new(ScriptLoader::new());
        Worker {
            name: self.name,
            prefix: self.prefix,
            conn: self.connection,
            scripts,
            options: self.options,
            on_completed: self.on_completed,
            on_failed: self.on_failed,
            on_active: self.on_active,
            on_error: self.on_error,
            _phantom: PhantomData,
        }
    }
}
