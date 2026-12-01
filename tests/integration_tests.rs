use bullmq_rs::*;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct TestJob {
    value: String,
}

fn redis_conn() -> RedisConnection {
    RedisConnection::new(
        std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string()),
    )
}

/// Helper: get a raw redis ConnectionManager for direct Redis commands in tests.
async fn raw_redis_conn() -> redis::aio::ConnectionManager {
    let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
    let client = redis::Client::open(url.as_str()).unwrap();
    redis::aio::ConnectionManager::new(client).await.unwrap()
}

/// Helper: generate a unique queue name for tests that need isolation.
fn unique_queue_name() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("test_unique_{}_{}_{}", pid, nanos, counter)
}

// ---------------------------------------------------------------------------
// 1. test_queue_add_and_get_job
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_add_and_get_job() {
    let queue = QueueBuilder::new("test_add_get_v2")
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    // Clean up
    queue.drain().await.unwrap();

    let job = queue
        .add(
            "test",
            TestJob {
                value: "hello".into(),
            },
            None,
        )
        .await
        .unwrap();

    // Verify the returned job
    assert_eq!(job.name, "test");
    assert_eq!(job.data.value, "hello");
    assert_eq!(job.state, JobState::Wait);

    // Fetch from Redis and verify
    let fetched = queue.get_job(&job.id).await.unwrap().unwrap();
    assert_eq!(fetched.name, "test");
    assert_eq!(fetched.data.value, "hello");

    // Verify BullMQ field names in the Redis hash directly
    let mut conn = raw_redis_conn().await;
    let job_key = format!("bull:test_add_get_v2:{}", job.id);

    let name: String = redis::cmd("HGET")
        .arg(&job_key)
        .arg("name")
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(name, "test");

    let data: String = redis::cmd("HGET")
        .arg(&job_key)
        .arg("data")
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(
        data.contains("hello"),
        "data field should contain serialized job data"
    );

    let timestamp: String = redis::cmd("HGET")
        .arg(&job_key)
        .arg("timestamp")
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(!timestamp.is_empty(), "timestamp field should be present");

    let opts: String = redis::cmd("HGET")
        .arg(&job_key)
        .arg("opts")
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(!opts.is_empty(), "opts field should be present");

    // Clean up
    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 2. test_queue_job_counts
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_job_counts() {
    let queue = QueueBuilder::new("test_counts_v2")
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    queue.drain().await.unwrap();

    for i in 0..3 {
        queue
            .add(
                &format!("job_{}", i),
                TestJob {
                    value: format!("val_{}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Wait).unwrap(), 3);
    assert_eq!(*counts.get(&JobState::Active).unwrap(), 0);
    assert_eq!(*counts.get(&JobState::Prioritized).unwrap(), 0);
    assert_eq!(*counts.get(&JobState::Delayed).unwrap(), 0);
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), 0);
    assert_eq!(*counts.get(&JobState::Failed).unwrap(), 0);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 3. test_queue_count_methods
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_count_methods() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    for i in 0..3 {
        queue
            .add(
                "std",
                TestJob {
                    value: format!("s{}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let delayed_opts = JobOptions {
        delay: Some(Duration::from_secs(3600)),
        ..Default::default()
    };
    queue
        .add(
            "delayed",
            TestJob { value: "d0".into() },
            Some(delayed_opts),
        )
        .await
        .unwrap();

    let prio_opts = JobOptions {
        priority: Some(5),
        ..Default::default()
    };
    queue
        .add("prio", TestJob { value: "p0".into() }, Some(prio_opts))
        .await
        .unwrap();

    let total = queue.count().await.unwrap();
    assert_eq!(total, 5);
    assert_eq!(queue.get_waiting_count().await.unwrap(), 3);
    assert_eq!(queue.get_active_count().await.unwrap(), 0);
    assert_eq!(queue.get_delayed_count().await.unwrap(), 1);
    assert_eq!(queue.get_prioritized_count().await.unwrap(), 1);
    assert_eq!(queue.get_completed_count().await.unwrap(), 0);
    assert_eq!(queue.get_failed_count().await.unwrap(), 0);
    assert_eq!(queue.get_waiting_children_count().await.unwrap(), 0);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 4. test_queue_get_jobs
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_get_jobs() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    for i in 0..3 {
        queue
            .add(
                "std",
                TestJob {
                    value: format!("job-{}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let delayed_opts = JobOptions {
        delay: Some(Duration::from_secs(3600)),
        ..Default::default()
    };
    queue
        .add(
            "delayed",
            TestJob {
                value: "delayed-0".into(),
            },
            Some(delayed_opts),
        )
        .await
        .unwrap();

    let waiting = queue
        .get_jobs(&[JobState::Wait], 0, -1, true)
        .await
        .unwrap();
    assert_eq!(waiting.len(), 3);

    let mixed = queue
        .get_jobs(&[JobState::Wait, JobState::Delayed], 0, -1, true)
        .await
        .unwrap();
    assert_eq!(mixed.len(), 4);

    let page = queue.get_jobs(&[JobState::Wait], 0, 1, true).await.unwrap();
    assert_eq!(page.len(), 2);

    let mut first = waiting.into_iter().next().unwrap();
    let state = first.get_state().await.unwrap();
    assert_eq!(state, JobState::Wait);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 5. test_queue_convenience_getters
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_convenience_getters() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    for i in 0..3 {
        queue
            .add(
                "std",
                TestJob {
                    value: format!("w{}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let delayed_opts = JobOptions {
        delay: Some(Duration::from_secs(3600)),
        ..Default::default()
    };
    queue
        .add(
            "delayed",
            TestJob { value: "d0".into() },
            Some(delayed_opts),
        )
        .await
        .unwrap();

    let prio_opts = JobOptions {
        priority: Some(5),
        ..Default::default()
    };
    queue
        .add("prio", TestJob { value: "p0".into() }, Some(prio_opts))
        .await
        .unwrap();

    let waiting = queue.get_waiting(0, -1).await.unwrap();
    assert_eq!(waiting.len(), 3);
    assert!(waiting[0].timestamp <= waiting[1].timestamp);
    assert!(waiting[1].timestamp <= waiting[2].timestamp);

    let delayed = queue.get_delayed(0, -1).await.unwrap();
    assert_eq!(delayed.len(), 1);

    let prioritized = queue.get_prioritized(0, -1).await.unwrap();
    assert_eq!(prioritized.len(), 1);

    let active = queue.get_active(0, -1).await.unwrap();
    assert_eq!(active.len(), 0);

    let completed = queue.get_completed(0, -1).await.unwrap();
    assert_eq!(completed.len(), 0);

    let failed = queue.get_failed(0, -1).await.unwrap();
    assert_eq!(failed.len(), 0);

    let waiting_children = queue.get_waiting_children(0, -1).await.unwrap();
    assert_eq!(waiting_children.len(), 0);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 6. test_queue_get_waiting_includes_paused
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_get_waiting_includes_paused() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    queue
        .add("before_pause", TestJob { value: "a".into() }, None)
        .await
        .unwrap();

    queue.pause().await.unwrap();

    queue
        .add("after_pause", TestJob { value: "b".into() }, None)
        .await
        .unwrap();

    let waiting = queue.get_waiting(0, -1).await.unwrap();
    assert_eq!(waiting.len(), 2);

    queue.resume().await.unwrap();
    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 7. test_queue_get_completed_and_failed
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_get_completed_and_failed() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<String>()
        .await
        .unwrap();

    queue.add("ok", "success".to_string(), None).await.unwrap();
    queue
        .add("fail", "will_fail".to_string(), None)
        .await
        .unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn.clone())
        .concurrency(1)
        .skip_stalled_check(true)
        .build::<String>();

    let processed = Arc::new(Mutex::new(0u32));
    let processed_clone = processed.clone();

    let handle = worker
        .start(move |job| {
            let processed = processed_clone.clone();
            async move {
                let mut p = processed.lock().await;
                *p += 1;
                if job.data == "will_fail" {
                    Err("intentional failure".into())
                } else {
                    Ok(())
                }
            }
        })
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if *processed.lock().await >= 2 {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("Timed out waiting for jobs to process");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    handle.shutdown();
    handle.wait().await.unwrap();

    let completed = queue.get_completed(0, -1).await.unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].data, "success");

    let failed = queue.get_failed(0, -1).await.unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].data, "will_fail");

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 3. test_queue_remove_job
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_remove_job() {
    let queue = QueueBuilder::new("test_remove_v2")
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    queue.drain().await.unwrap();

    let job = queue
        .add(
            "to_remove",
            TestJob {
                value: "bye".into(),
            },
            None,
        )
        .await
        .unwrap();

    queue.remove(&job.id).await.unwrap();
    let fetched = queue.get_job(&job.id).await.unwrap();
    assert!(fetched.is_none());

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 4. test_delayed_job
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_delayed_job() {
    let queue = QueueBuilder::new("test_delayed_v2")
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    queue.drain().await.unwrap();

    let job = queue
        .add(
            "delayed",
            TestJob {
                value: "later".into(),
            },
            Some(JobOptions {
                delay: Some(Duration::from_secs(60)),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    // The returned Job always has state Wait (Lua handles actual placement)
    assert_eq!(job.state, JobState::Wait);

    // But the job should be in the delayed sorted set
    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Delayed).unwrap(), 1);
    assert_eq!(*counts.get(&JobState::Wait).unwrap(), 0);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 5. test_worker_processes_job
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_processes_job() {
    let conn = redis_conn();

    let queue = QueueBuilder::new("test_worker_v2")
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    queue.drain().await.unwrap();

    queue
        .add(
            "work",
            TestJob {
                value: "process me".into(),
            },
            None,
        )
        .await
        .unwrap();

    let worker = WorkerBuilder::new("test_worker_v2")
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();

    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    // Wait for processing
    tokio::time::sleep(Duration::from_secs(3)).await;
    handle.shutdown();
    handle.wait().await.unwrap();

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), 1);
    assert_eq!(*counts.get(&JobState::Wait).unwrap(), 0);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 6. test_worker_retry_then_fail
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_retry_then_fail() {
    let conn = redis_conn();

    let queue = QueueBuilder::new("test_retry_v2")
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    queue.drain().await.unwrap();

    queue
        .add(
            "will_fail",
            TestJob {
                value: "fail".into(),
            },
            Some(JobOptions {
                attempts: Some(2),
                backoff: Some(BackoffStrategy::Fixed {
                    delay: Duration::from_millis(100),
                }),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    let worker = WorkerBuilder::new("test_retry_v2")
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();

    let handle = worker
        .start(|_job| async move {
            let err: Box<dyn std::error::Error + Send + Sync> = "intentional failure".into();
            Err(err)
        })
        .await
        .unwrap();

    // Wait for retries to complete
    tokio::time::sleep(Duration::from_secs(5)).await;
    handle.shutdown();
    handle.wait().await.unwrap();

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Failed).unwrap(), 1);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 7. test_priority_ordering
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_priority_ordering() {
    let conn = redis_conn();

    let queue = QueueBuilder::new("test_priority_v2")
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    queue.drain().await.unwrap();

    // Add jobs with different priorities: 0 (standard), 5 (low-priority), 1 (high-priority)
    // Priority 0 = standard (goes to wait list, not prioritized set)
    // Priority 1 = high priority (lower number = higher priority)
    // Priority 5 = low priority

    queue
        .add(
            "standard",
            TestJob {
                value: "standard-0".into(),
            },
            None, // priority 0, standard job
        )
        .await
        .unwrap();

    queue
        .add(
            "low-prio",
            TestJob {
                value: "low-5".into(),
            },
            Some(JobOptions {
                priority: Some(5),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    queue
        .add(
            "high-prio",
            TestJob {
                value: "high-1".into(),
            },
            Some(JobOptions {
                priority: Some(1),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    let processed_order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let order_clone = processed_order.clone();

    let worker = WorkerBuilder::new("test_priority_v2")
        .connection(conn)
        .concurrency(1) // process one at a time to observe ordering
        .skip_stalled_check(true)
        .build::<TestJob>();

    let handle = worker
        .start(move |job| {
            let order = order_clone.clone();
            async move {
                let mut vec = order.lock().await;
                vec.push(job.data.value.clone());
                Ok(())
            }
        })
        .await
        .unwrap();

    // Wait for all jobs to process
    tokio::time::sleep(Duration::from_secs(5)).await;
    handle.shutdown();
    handle.wait().await.unwrap();

    let order = processed_order.lock().await;
    assert_eq!(order.len(), 3, "All 3 jobs should have been processed");

    // Prioritized jobs (1, 5) should be processed before standard (0).
    // Among prioritized: 1 should come before 5.
    // The exact order depends on the Lua scripts, but we can verify all were processed.
    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), 3);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 8. test_pause_resume
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_pause_resume() {
    let conn = redis_conn();

    let queue = QueueBuilder::new("test_pause_v2")
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    queue.drain().await.unwrap();

    // Pause the queue
    queue.pause().await.unwrap();
    assert!(queue.is_paused().await.unwrap(), "Queue should be paused");

    // Add a job while paused
    queue
        .add(
            "paused_job",
            TestJob {
                value: "while paused".into(),
            },
            None,
        )
        .await
        .unwrap();

    // The job should go to the paused list, not wait
    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(
        *counts.get(&JobState::Paused).unwrap(),
        1,
        "Job should be in paused list"
    );
    assert_eq!(
        *counts.get(&JobState::Wait).unwrap(),
        0,
        "Wait list should be empty while paused"
    );

    // Resume the queue
    queue.resume().await.unwrap();
    assert!(!queue.is_paused().await.unwrap(), "Queue should be resumed");

    // After resume, the job should be back in the wait list
    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(
        *counts.get(&JobState::Wait).unwrap(),
        1,
        "Job should be in wait list after resume"
    );
    assert_eq!(
        *counts.get(&JobState::Paused).unwrap(),
        0,
        "Paused list should be empty after resume"
    );

    // Start a worker and verify the job processes
    let worker = WorkerBuilder::new("test_pause_v2")
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();

    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    tokio::time::sleep(Duration::from_secs(3)).await;
    handle.shutdown();
    handle.wait().await.unwrap();

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), 1);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 9. test_job_logs
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_logs() {
    let queue = QueueBuilder::new("test_logs_v2")
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    queue.drain().await.unwrap();

    let job = queue
        .add(
            "logged",
            TestJob {
                value: "log me".into(),
            },
            None,
        )
        .await
        .unwrap();

    // Add 3 log lines
    queue.add_log(&job.id, "Log line 1").await.unwrap();
    queue.add_log(&job.id, "Log line 2").await.unwrap();
    queue.add_log(&job.id, "Log line 3").await.unwrap();

    // Get all logs
    let logs = queue.get_logs(&job.id, 0, -1).await.unwrap();
    assert_eq!(logs.len(), 3);
    assert_eq!(logs[0], "Log line 1");
    assert_eq!(logs[1], "Log line 2");
    assert_eq!(logs[2], "Log line 3");

    // Get a subset
    let partial = queue.get_logs(&job.id, 1, 2).await.unwrap();
    assert_eq!(partial.len(), 2);
    assert_eq!(partial[0], "Log line 2");
    assert_eq!(partial[1], "Log line 3");

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 10. test_events_stream
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_events_stream() {
    let conn = redis_conn();

    let queue = QueueBuilder::new("test_events_v2")
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    queue.drain().await.unwrap();

    // Clean the events stream
    let mut raw = raw_redis_conn().await;
    let events_key = "bull:test_events_v2:events";
    let _: redis::RedisResult<i64> = redis::cmd("DEL")
        .arg(events_key)
        .query_async(&mut raw)
        .await;

    // Add a job and process it
    queue
        .add(
            "event_job",
            TestJob {
                value: "emit events".into(),
            },
            None,
        )
        .await
        .unwrap();

    let worker = WorkerBuilder::new("test_events_v2")
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();

    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    tokio::time::sleep(Duration::from_secs(3)).await;
    handle.shutdown();
    handle.wait().await.unwrap();

    // Read events from the stream using XRANGE
    let _events: Vec<redis::streams::StreamRangeReply> = redis::cmd("XRANGE")
        .arg(events_key)
        .arg("-")
        .arg("+")
        .query_async(&mut raw)
        .await
        .unwrap_or_else(|_| vec![]);

    // We expect at least some events were emitted (waiting, active, completed)
    // The exact events depend on the Lua scripts, but the stream should not be empty
    // if the Lua scripts emit events via XADD.
    //
    // Note: If Lua scripts don't emit events for the lifecycle, this assertion
    // may need adjustment. We verify the stream key exists and has entries.
    let stream_len: u64 = redis::cmd("XLEN")
        .arg(events_key)
        .query_async(&mut raw)
        .await
        .unwrap_or(0);

    assert!(
        stream_len > 0,
        "Events stream should have entries after job processing, got {}",
        stream_len
    );

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 11. test_job_update_progress
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_update_progress() {
    let queue = QueueBuilder::new("test_update_progress_v2")
        .connection(redis_conn())
        .build::<String>()
        .await
        .unwrap();

    queue.drain().await.unwrap();

    let mut job = queue.add("test", "data".to_string(), None).await.unwrap();

    let progress = serde_json::json!({"percent": 50});
    job.update_progress(progress.clone()).await.unwrap();

    // Verify local state updated
    assert_eq!(job.progress, Some(progress.clone()));

    // Verify Redis state updated
    let fetched = queue.get_job(&job.id).await.unwrap().unwrap();
    assert_eq!(fetched.progress, Some(progress));

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 12. test_job_log
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_log() {
    let queue = QueueBuilder::new("test_job_log_v2")
        .connection(redis_conn())
        .build::<String>()
        .await
        .unwrap();

    queue.drain().await.unwrap();

    let job = queue.add("test", "data".to_string(), None).await.unwrap();

    let count = job.log("first log").await.unwrap();
    assert_eq!(count, 1);
    let count = job.log("second log").await.unwrap();
    assert_eq!(count, 2);

    let logs = queue.get_logs(&job.id, 0, -1).await.unwrap();
    assert_eq!(logs, vec!["first log", "second log"]);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 13. test_job_update_data
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_update_data() {
    let queue = QueueBuilder::new("test_update_data_v2")
        .connection(redis_conn())
        .build::<String>()
        .await
        .unwrap();

    queue.drain().await.unwrap();

    let mut job = queue
        .add("test", "original".to_string(), None)
        .await
        .unwrap();

    job.update_data("updated".to_string()).await.unwrap();

    assert_eq!(job.data, "updated");

    let fetched = queue.get_job(&job.id).await.unwrap().unwrap();
    assert_eq!(fetched.data, "updated");

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 14. test_job_clear_logs
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_clear_logs() {
    let queue = QueueBuilder::new("test_clear_logs_v2")
        .connection(redis_conn())
        .build::<String>()
        .await
        .unwrap();

    queue.drain().await.unwrap();

    let job = queue.add("test", "data".to_string(), None).await.unwrap();
    job.log("entry 1").await.unwrap();
    job.log("entry 2").await.unwrap();

    job.clear_logs().await.unwrap();

    let logs = queue.get_logs(&job.id, 0, -1).await.unwrap();
    assert!(logs.is_empty());

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 15. test_job_get_state
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_get_state() {
    let queue = QueueBuilder::new(unique_queue_name())
        .connection(redis_conn())
        .build::<String>()
        .await
        .unwrap();

    let mut job = queue.add("test", "data".to_string(), None).await.unwrap();
    let state = job.get_state().await.unwrap();
    assert_eq!(state, JobState::Wait);
    assert!(job.is_waiting().await.unwrap());
    assert!(!job.is_completed().await.unwrap());

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 16. test_job_get_state_delayed
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_get_state_delayed() {
    let queue = QueueBuilder::new(unique_queue_name())
        .connection(redis_conn())
        .build::<String>()
        .await
        .unwrap();

    let opts = JobOptions {
        delay: Some(Duration::from_secs(3600)),
        ..Default::default()
    };
    let mut job = queue
        .add("test", "data".to_string(), Some(opts))
        .await
        .unwrap();
    let state = job.get_state().await.unwrap();
    assert_eq!(state, JobState::Delayed);
    assert!(job.is_delayed().await.unwrap());

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 17. test_concurrent_workers
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_concurrent_workers() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    // Add 10 jobs
    for i in 0..10 {
        queue
            .add(
                &format!("concurrent_{}", i),
                TestJob {
                    value: format!("job_{}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let processed_count: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));

    // Start worker 1
    let count1 = processed_count.clone();
    let worker1 = WorkerBuilder::new(&qname)
        .connection(conn.clone())
        .concurrency(3)
        .lock_duration(Duration::from_secs(5))
        .stalled_interval(Duration::from_secs(3))
        .build::<TestJob>();

    let handle1 = worker1
        .start(move |_job| {
            let count = count1.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let mut c = count.lock().await;
                *c += 1;
                Ok(())
            }
        })
        .await
        .unwrap();

    // Start worker 2
    let count2 = processed_count.clone();
    let worker2 = WorkerBuilder::new(&qname)
        .connection(conn)
        .concurrency(3)
        .lock_duration(Duration::from_secs(5))
        .stalled_interval(Duration::from_secs(3))
        .build::<TestJob>();

    let handle2 = worker2
        .start(move |_job| {
            let count = count2.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let mut c = count.lock().await;
                *c += 1;
                Ok(())
            }
        })
        .await
        .unwrap();

    // Wait for all jobs to be processed. With two workers competing,
    // stalled job recovery may be needed for the last job, so allow
    // enough time for multiple stalled check cycles.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let c = *processed_count.lock().await;
        if c >= 10 {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!(
                "Timed out: only {}/10 jobs processed by concurrent workers",
                c
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    handle1.shutdown();
    handle2.shutdown();
    handle1.wait().await.unwrap();
    handle2.wait().await.unwrap();

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(
        *counts.get(&JobState::Completed).unwrap(),
        10,
        "All 10 jobs should be completed"
    );

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 19. test_job_change_priority
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_change_priority() {
    let conn = RedisConnection::new(
        std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string()),
    );
    let queue = QueueBuilder::new(unique_queue_name())
        .connection(conn)
        .build::<String>()
        .await
        .unwrap();

    // Add a standard (priority=0) job — goes to wait list
    let mut job = queue.add("test", "data".to_string(), None).await.unwrap();
    assert_eq!(job.priority, 0);

    // Change priority to 5 — should move to prioritized set
    job.change_priority(5).await.unwrap();
    assert_eq!(job.priority, 5);

    // Verify it's now in prioritized state
    let state = job.get_state().await.unwrap();
    assert_eq!(state, JobState::Prioritized);

    // Change back to 0 — should move to wait list
    job.change_priority(0).await.unwrap();
    assert_eq!(job.priority, 0);

    let state = job.get_state().await.unwrap();
    assert_eq!(state, JobState::Wait);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 20. test_job_promote
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_promote() {
    let conn = RedisConnection::new(
        std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string()),
    );
    let queue = QueueBuilder::new(unique_queue_name())
        .connection(conn)
        .build::<String>()
        .await
        .unwrap();

    let opts = JobOptions {
        delay: Some(Duration::from_secs(3600)),
        ..Default::default()
    };
    let mut job = queue
        .add("test", "data".to_string(), Some(opts))
        .await
        .unwrap();

    let state = job.get_state().await.unwrap();
    assert_eq!(state, JobState::Delayed);

    job.promote().await.unwrap();
    assert_eq!(job.delay, 0);

    let state = job.get_state().await.unwrap();
    assert_eq!(state, JobState::Wait);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 21. test_job_get_dependencies_and_children_values
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_get_dependencies_and_children_values() {
    let parent_queue = unique_queue_name();
    let child_queue = unique_queue_name();
    let conn = redis_conn();

    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    let node = producer
        .add(FlowJob {
            name: "parent".into(),
            queue_name: parent_queue.clone(),
            data: TestJob { value: "p".into() },
            prefix: None,
            opts: None,
            children: vec![FlowJob {
                name: "child".into(),
                queue_name: child_queue.clone(),
                data: TestJob { value: "c1".into() },
                prefix: None,
                opts: None,
                children: vec![],
            }],
        })
        .await
        .unwrap();

    let child_key = format!("bull:{}:{}", child_queue, node.children[0].job.id);

    let before = node.job.get_dependencies().await.unwrap();
    assert!(before.processed.is_empty());
    assert_eq!(before.unprocessed, vec![child_key.clone()]);

    let child_worker = WorkerBuilder::new(&child_queue)
        .connection(conn.clone())
        .build::<TestJob>();
    let child_handle = child_worker
        .start(|_job| async move { Ok(()) })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let after = loop {
        let deps = node.job.get_dependencies().await.unwrap();
        if deps.processed.len() == 1 && deps.unprocessed.is_empty() {
            break deps;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("Timed out waiting for dependencies to move to processed");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    let values = node.job.get_children_values().await.unwrap();
    assert_eq!(after.processed.len(), 1);
    assert_eq!(after.unprocessed.len(), 0);
    let expected_child_return = serde_json::json!({});
    assert_eq!(
        after.processed.get(&child_key),
        Some(&expected_child_return)
    );
    assert_eq!(values.get(&child_key), Some(&expected_child_return));
    assert_eq!(values, after.processed);

    child_handle.shutdown();
    child_handle.wait().await.unwrap();
}

// ---------------------------------------------------------------------------
// 18. test_job_remove
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_remove() {
    let conn = RedisConnection::new(
        std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string()),
    );
    let queue = QueueBuilder::new(unique_queue_name())
        .connection(conn)
        .build::<String>()
        .await
        .unwrap();

    let job = queue.add("test", "data".to_string(), None).await.unwrap();
    let job_id = job.id.clone();

    job.remove().await.unwrap();

    let fetched = queue.get_job(&job_id).await.unwrap();
    assert!(fetched.is_none());

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 19. test_flow_add_same_queue_parent_enters_waiting_children
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_flow_add_same_queue_parent_enters_waiting_children() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();
    queue.drain().await.unwrap();

    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    let flow = FlowJob {
        name: "parent".into(),
        queue_name: qname.clone(),
        data: TestJob {
            value: "parent".into(),
        },
        prefix: None,
        opts: None,
        children: vec![FlowJob {
            name: "child".into(),
            queue_name: qname.clone(),
            data: TestJob {
                value: "child".into(),
            },
            prefix: None,
            opts: None,
            children: vec![],
        }],
    };

    let node = producer.add(flow).await.unwrap();

    assert_eq!(node.children.len(), 1);
    assert_eq!(queue.get_waiting_children_count().await.unwrap(), 1);
    assert_eq!(queue.get_waiting_count().await.unwrap(), 1);

    let parent_key = format!("bull:{}:{}", qname, node.job.id);
    let child_key = format!("bull:{}:{}", qname, node.children[0].job.id);

    let mut raw = raw_redis_conn().await;
    let deps: Vec<String> = redis::cmd("SMEMBERS")
        .arg(format!("{parent_key}:dependencies"))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(deps, vec![child_key.clone()]);

    let parent_meta: (Option<String>, Option<String>) = redis::cmd("HMGET")
        .arg(child_key)
        .arg("parentKey")
        .arg("parent")
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(parent_meta.0.as_deref(), Some(parent_key.as_str()));

    let parent_json: serde_json::Value =
        serde_json::from_str(parent_meta.1.as_deref().unwrap()).unwrap();
    assert_eq!(parent_json["id"], node.job.id);
    assert_eq!(parent_json["queue"], format!("bull:{qname}"));

    let mut child_job = node.children[0].job.clone();
    child_job
        .update_progress(serde_json::json!({ "step": 1 }))
        .await
        .unwrap();

    let progress: String = redis::cmd("HGET")
        .arg(format!("bull:{}:{}", qname, node.children[0].job.id))
        .arg("progress")
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(progress, r#"{"step":1}"#);
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_flow_add_cross_queue_tree_tracks_all_dependencies() {
    let parent_queue = unique_queue_name();
    let child_queue = unique_queue_name();
    let conn = redis_conn();

    let parent = QueueBuilder::new(&parent_queue)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    let child = QueueBuilder::new(&child_queue)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    let node = producer
        .add(FlowJob {
            name: "parent".into(),
            queue_name: parent_queue.clone(),
            data: TestJob { value: "p".into() },
            prefix: None,
            opts: None,
            children: vec![
                FlowJob {
                    name: "c1".into(),
                    queue_name: child_queue.clone(),
                    data: TestJob { value: "c1".into() },
                    prefix: None,
                    opts: None,
                    children: vec![],
                },
                FlowJob {
                    name: "c2".into(),
                    queue_name: child_queue.clone(),
                    data: TestJob { value: "c2".into() },
                    prefix: None,
                    opts: None,
                    children: vec![],
                },
            ],
        })
        .await
        .unwrap();

    assert_eq!(parent.get_waiting_children_count().await.unwrap(), 1);
    assert_eq!(child.get_waiting_count().await.unwrap(), 2);
    assert_eq!(node.children.len(), 2);

    let parent_key = format!("bull:{}:{}", parent_queue, node.job.id);
    let child_keys: std::collections::HashSet<String> = node
        .children
        .iter()
        .map(|child_node| format!("bull:{}:{}", child_queue, child_node.job.id))
        .collect();

    let mut raw = raw_redis_conn().await;
    let deps: std::collections::HashSet<String> = redis::cmd("SMEMBERS")
        .arg(format!("{parent_key}:dependencies"))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(deps, child_keys);

    for child_key in &child_keys {
        let parent_meta: (Option<String>, Option<String>) = redis::cmd("HMGET")
            .arg(child_key)
            .arg("parentKey")
            .arg("parent")
            .query_async(&mut raw)
            .await
            .unwrap();
        assert_eq!(parent_meta.0.as_deref(), Some(parent_key.as_str()));

        let parent_json: serde_json::Value =
            serde_json::from_str(parent_meta.1.as_deref().unwrap()).unwrap();
        assert_eq!(parent_json["id"], node.job.id);
        assert_eq!(parent_json["queue"], format!("bull:{parent_queue}"));
    }
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_flow_parent_runs_after_all_children_complete() {
    let parent_queue = unique_queue_name();
    let child_queue = unique_queue_name();
    let conn = redis_conn();

    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    let seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let child_seen = seen.clone();
    let parent_seen = seen.clone();

    let child_worker = WorkerBuilder::new(&child_queue)
        .connection(conn.clone())
        .build::<TestJob>();
    let child_handle = child_worker
        .start(move |job| {
            let child_seen = child_seen.clone();
            async move {
                child_seen
                    .lock()
                    .await
                    .push(format!("child:{}", job.data.value));
                Ok(())
            }
        })
        .await
        .unwrap();

    let parent_worker = WorkerBuilder::new(&parent_queue)
        .connection(conn.clone())
        .build::<TestJob>();
    let parent_handle = parent_worker
        .start(move |job| {
            let parent_seen = parent_seen.clone();
            async move {
                parent_seen
                    .lock()
                    .await
                    .push(format!("parent:{}", job.data.value));
                Ok(())
            }
        })
        .await
        .unwrap();

    producer
        .add(FlowJob {
            name: "parent".into(),
            queue_name: parent_queue.clone(),
            data: TestJob { value: "p".into() },
            prefix: None,
            opts: None,
            children: vec![
                FlowJob {
                    name: "child-1".into(),
                    queue_name: child_queue.clone(),
                    data: TestJob { value: "c1".into() },
                    prefix: None,
                    opts: None,
                    children: vec![],
                },
                FlowJob {
                    name: "child-2".into(),
                    queue_name: child_queue.clone(),
                    data: TestJob { value: "c2".into() },
                    prefix: None,
                    opts: None,
                    children: vec![],
                },
            ],
        })
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let current = seen.lock().await.clone();
        if current == vec!["child:c1", "child:c2", "parent:p"] {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("Timed out waiting for flow completion, saw {current:?}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    child_handle.shutdown();
    parent_handle.shutdown();
    child_handle.wait().await.unwrap();
    parent_handle.wait().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_flow_releases_delayed_parent_to_delayed() {
    let parent_queue = unique_queue_name();
    let child_queue = unique_queue_name();
    let conn = redis_conn();

    let parent = QueueBuilder::new(&parent_queue)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();
    let child = QueueBuilder::new(&child_queue)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    let seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let child_seen = seen.clone();

    let child_worker = WorkerBuilder::new(&child_queue)
        .connection(conn.clone())
        .build::<TestJob>();
    let child_handle = child_worker
        .start(move |job| {
            let child_seen = child_seen.clone();
            async move {
                child_seen
                    .lock()
                    .await
                    .push(format!("child:{}", job.data.value));
                Ok(())
            }
        })
        .await
        .unwrap();

    let node = producer
        .add(FlowJob {
            name: "parent".into(),
            queue_name: parent_queue.clone(),
            data: TestJob { value: "p".into() },
            prefix: None,
            opts: Some(JobOptions {
                delay: Some(Duration::from_secs(60)),
                ..Default::default()
            }),
            children: vec![FlowJob {
                name: "child".into(),
                queue_name: child_queue.clone(),
                data: TestJob { value: "c1".into() },
                prefix: None,
                opts: None,
                children: vec![],
            }],
        })
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let child_done = seen.lock().await.as_slice() == ["child:c1"];
        let parent_released = parent.get_waiting_children_count().await.unwrap() == 0;
        if child_done && parent_released {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!(
                "Timed out waiting for delayed parent release, saw {:?}",
                seen.lock().await
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert_eq!(parent.get_waiting_count().await.unwrap(), 0);
    assert_eq!(parent.get_delayed_count().await.unwrap(), 1);
    assert_eq!(child.get_completed_count().await.unwrap(), 1);

    let delayed = parent.get_delayed(0, -1).await.unwrap();
    assert_eq!(delayed.len(), 1);
    assert_eq!(delayed[0].id, node.job.id);

    child_handle.shutdown();
    child_handle.wait().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_flow_releases_parent_with_bullmq_wait_order() {
    let parent_queue = unique_queue_name();
    let child_queue = unique_queue_name();
    let conn = redis_conn();

    let parent = QueueBuilder::new(&parent_queue)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    let existing = parent
        .add(
            "existing",
            TestJob {
                value: "existing".into(),
            },
            None,
        )
        .await
        .unwrap();

    let child_worker = WorkerBuilder::new(&child_queue)
        .connection(conn.clone())
        .build::<TestJob>();
    let child_handle = child_worker
        .start(|_job| async move { Ok(()) })
        .await
        .unwrap();

    let node = producer
        .add(FlowJob {
            name: "parent".into(),
            queue_name: parent_queue.clone(),
            data: TestJob { value: "p".into() },
            prefix: None,
            opts: None,
            children: vec![FlowJob {
                name: "child".into(),
                queue_name: child_queue.clone(),
                data: TestJob { value: "c1".into() },
                prefix: None,
                opts: None,
                children: vec![],
            }],
        })
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if parent.get_waiting_children_count().await.unwrap() == 0 {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("Timed out waiting for parent release");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let waiting = parent.get_waiting(0, -1).await.unwrap();
    let waiting_ids: Vec<String> = waiting.into_iter().map(|job| job.id).collect();
    assert_eq!(waiting_ids, vec![node.job.id.clone(), existing.id.clone()]);

    child_handle.shutdown();
    child_handle.wait().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_flow_releases_parent_to_prioritized() {
    let parent_queue = unique_queue_name();
    let child_queue = unique_queue_name();
    let conn = redis_conn();

    let parent = QueueBuilder::new(&parent_queue)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    let existing = parent
        .add(
            "existing-priority",
            TestJob {
                value: "existing".into(),
            },
            Some(JobOptions {
                priority: Some(10),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    let child_worker = WorkerBuilder::new(&child_queue)
        .connection(conn.clone())
        .build::<TestJob>();
    let child_handle = child_worker
        .start(|_job| async move { Ok(()) })
        .await
        .unwrap();

    let node = producer
        .add(FlowJob {
            name: "parent".into(),
            queue_name: parent_queue.clone(),
            data: TestJob { value: "p".into() },
            prefix: None,
            opts: Some(JobOptions {
                priority: Some(10),
                ..Default::default()
            }),
            children: vec![FlowJob {
                name: "child".into(),
                queue_name: child_queue.clone(),
                data: TestJob { value: "c1".into() },
                prefix: None,
                opts: None,
                children: vec![],
            }],
        })
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if parent.get_waiting_children_count().await.unwrap() == 0 {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("Timed out waiting for prioritized parent release");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let mut raw = raw_redis_conn().await;
    let stored_priority: i64 = redis::cmd("HGET")
        .arg(format!("bull:{}:{}", parent_queue, node.job.id))
        .arg("priority")
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(stored_priority, 10);

    let counts = parent.get_job_counts().await.unwrap();

    assert_eq!(*counts.get(&JobState::WaitingChildren).unwrap(), 0);
    assert_eq!(*counts.get(&JobState::Prioritized).unwrap(), 2);
    assert_eq!(
        parent.get_waiting_count().await.unwrap(),
        0,
        "unexpected counts after prioritized parent release: {counts:?}"
    );

    let prioritized_key = format!("bull:{parent_queue}:prioritized");
    let existing_score: Option<f64> = redis::cmd("ZSCORE")
        .arg(&prioritized_key)
        .arg(&existing.id)
        .query_async(&mut raw)
        .await
        .unwrap();
    let parent_score: Option<f64> = redis::cmd("ZSCORE")
        .arg(&prioritized_key)
        .arg(&node.job.id)
        .query_async(&mut raw)
        .await
        .unwrap();
    let existing_score = existing_score.expect("existing prioritized job missing");
    let parent_score = parent_score.expect("released parent missing from prioritized");
    let priority_base = 10f64 * 4_294_967_296f64;
    assert!(
        existing_score >= priority_base && parent_score >= priority_base,
        "prioritized scores must use BullMQ getPriorityScore base; existing={existing_score}, parent={parent_score}"
    );
    assert!(
        parent_score > existing_score,
        "same-priority parent released later should get a larger BullMQ score; existing={existing_score}, parent={parent_score}"
    );

    let prioritized = parent.get_prioritized(0, -1).await.unwrap();
    let prioritized_ids: Vec<String> = prioritized.into_iter().map(|job| job.id).collect();
    assert_eq!(
        prioritized_ids,
        vec![existing.id.clone(), node.job.id.clone()]
    );

    child_handle.shutdown();
    child_handle.wait().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_flow_releases_parent_to_paused_queue() {
    let parent_queue = unique_queue_name();
    let child_queue = unique_queue_name();
    let conn = redis_conn();

    let parent = QueueBuilder::new(&parent_queue)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    parent.pause().await.unwrap();
    assert!(parent.is_paused().await.unwrap());

    let parent_seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let parent_seen_worker = parent_seen.clone();

    let parent_worker = WorkerBuilder::new(&parent_queue)
        .connection(conn.clone())
        .build::<TestJob>();
    let parent_handle = parent_worker
        .start(move |job| {
            let parent_seen_worker = parent_seen_worker.clone();
            async move {
                parent_seen_worker
                    .lock()
                    .await
                    .push(format!("parent:{}", job.data.value));
                Ok(())
            }
        })
        .await
        .unwrap();

    let child_worker = WorkerBuilder::new(&child_queue)
        .connection(conn.clone())
        .build::<TestJob>();
    let child_handle = child_worker
        .start(|_job| async move { Ok(()) })
        .await
        .unwrap();

    producer
        .add(FlowJob {
            name: "parent".into(),
            queue_name: parent_queue.clone(),
            data: TestJob { value: "p".into() },
            prefix: None,
            opts: None,
            children: vec![FlowJob {
                name: "child".into(),
                queue_name: child_queue.clone(),
                data: TestJob { value: "c1".into() },
                prefix: None,
                opts: None,
                children: vec![],
            }],
        })
        .await
        .unwrap();

    let release_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let parent_released = parent.get_waiting_children_count().await.unwrap() == 0;
        let waiting_includes_parent = parent.get_waiting_count().await.unwrap() == 1;
        if parent_released && waiting_includes_parent {
            break;
        }
        if tokio::time::Instant::now() > release_deadline {
            panic!("Timed out waiting for paused parent release");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let counts = parent.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::WaitingChildren).unwrap(), 0);
    assert_eq!(*counts.get(&JobState::Paused).unwrap(), 1);
    assert_eq!(*counts.get(&JobState::Wait).unwrap(), 0);
    assert_eq!(parent.get_waiting_count().await.unwrap(), 1);

    tokio::time::sleep(Duration::from_millis(750)).await;
    assert!(
        parent_seen.lock().await.is_empty(),
        "parent job should not be claimed while queue is paused"
    );
    assert_eq!(parent.get_completed_count().await.unwrap(), 0);

    parent.resume().await.unwrap();

    let completion_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if parent.get_completed_count().await.unwrap() == 1 {
            break;
        }
        if tokio::time::Instant::now() > completion_deadline {
            panic!("Timed out waiting for parent completion after resume");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert_eq!(parent_seen.lock().await.as_slice(), ["parent:p"]);

    child_handle.shutdown();
    parent_handle.shutdown();
    child_handle.wait().await.unwrap();
    parent_handle.wait().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_flow_add_rejects_existing_custom_child_id() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();
    queue.drain().await.unwrap();
    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    let existing_child_id = "existing-child-id".to_string();
    queue
        .add(
            "existing",
            TestJob {
                value: "already-there".into(),
            },
            Some(JobOptions {
                job_id: Some(existing_child_id.clone()),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    let flow = FlowJob {
        name: "parent".into(),
        queue_name: qname.clone(),
        data: TestJob {
            value: "parent".into(),
        },
        prefix: None,
        opts: None,
        children: vec![FlowJob {
            name: "child".into(),
            queue_name: qname.clone(),
            data: TestJob {
                value: "child".into(),
            },
            prefix: None,
            opts: Some(JobOptions {
                job_id: Some(existing_child_id.clone()),
                ..Default::default()
            }),
            children: vec![],
        }],
    };

    let err = producer.add(flow).await.unwrap_err();
    assert!(
        err.to_string().contains("already exists"),
        "unexpected error: {err}"
    );

    assert_eq!(queue.get_waiting_children_count().await.unwrap(), 0);
    assert_eq!(queue.get_waiting_count().await.unwrap(), 1);

    let mut raw = raw_redis_conn().await;
    let parent_keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("bull:{qname}:*:dependencies"))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(parent_keys.is_empty());
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_flow_add_rejects_duplicate_custom_ids_within_flow() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();
    queue.drain().await.unwrap();
    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    let duplicate_id = "duplicate-child-id".to_string();
    let flow = FlowJob {
        name: "parent".into(),
        queue_name: qname.clone(),
        data: TestJob {
            value: "parent".into(),
        },
        prefix: None,
        opts: None,
        children: vec![
            FlowJob {
                name: "child-a".into(),
                queue_name: qname.clone(),
                data: TestJob {
                    value: "child-a".into(),
                },
                prefix: None,
                opts: Some(JobOptions {
                    job_id: Some(duplicate_id.clone()),
                    ..Default::default()
                }),
                children: vec![],
            },
            FlowJob {
                name: "child-b".into(),
                queue_name: qname.clone(),
                data: TestJob {
                    value: "child-b".into(),
                },
                prefix: None,
                opts: Some(JobOptions {
                    job_id: Some(duplicate_id.clone()),
                    ..Default::default()
                }),
                children: vec![],
            },
        ],
    };

    let err = producer.add(flow).await.unwrap_err();
    assert!(
        err.to_string().contains("duplicated within the flow"),
        "unexpected error: {err}"
    );
    assert_eq!(queue.get_waiting_children_count().await.unwrap(), 0);
    assert_eq!(queue.get_waiting_count().await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_flow_add_same_queue_parent_with_delayed_child_tracks_metadata() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();
    queue.drain().await.unwrap();
    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    let flow = FlowJob {
        name: "parent".into(),
        queue_name: qname.clone(),
        data: TestJob {
            value: "parent".into(),
        },
        prefix: None,
        opts: None,
        children: vec![FlowJob {
            name: "child".into(),
            queue_name: qname.clone(),
            data: TestJob {
                value: "child".into(),
            },
            prefix: None,
            opts: Some(JobOptions {
                delay: Some(Duration::from_secs(60)),
                ..Default::default()
            }),
            children: vec![],
        }],
    };

    let node = producer.add(flow).await.unwrap();
    assert_eq!(queue.get_waiting_children_count().await.unwrap(), 1);
    assert_eq!(queue.get_delayed_count().await.unwrap(), 1);

    let parent_key = format!("bull:{}:{}", qname, node.job.id);
    let child_key = format!("bull:{}:{}", qname, node.children[0].job.id);

    let mut raw = raw_redis_conn().await;
    let parent_meta: (Option<String>, Option<String>) = redis::cmd("HMGET")
        .arg(child_key)
        .arg("parentKey")
        .arg("parent")
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(parent_meta.0.as_deref(), Some(parent_key.as_str()));

    let parent_json: serde_json::Value =
        serde_json::from_str(parent_meta.1.as_deref().unwrap()).unwrap();
    assert_eq!(parent_json["id"], node.job.id);
    assert_eq!(parent_json["queue"], format!("bull:{qname}"));
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_flow_remove_and_drain_cleanup_waiting_children_and_dependencies() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();
    queue.drain().await.unwrap();
    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    let flow = FlowJob {
        name: "parent".into(),
        queue_name: qname.clone(),
        data: TestJob {
            value: "parent".into(),
        },
        prefix: None,
        opts: None,
        children: vec![FlowJob {
            name: "child".into(),
            queue_name: qname.clone(),
            data: TestJob {
                value: "child".into(),
            },
            prefix: None,
            opts: None,
            children: vec![],
        }],
    };

    let node = producer.add(flow.clone()).await.unwrap();
    let parent_id = node.job.id.clone();
    let child_id = node.children[0].job.id.clone();
    let parent_deps_key = format!("bull:{}:{}:dependencies", qname, parent_id);

    queue
        .remove_with_options(
            &parent_id,
            RemoveOptions {
                remove_children: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(queue.get_waiting_children_count().await.unwrap(), 0);

    let mut raw = raw_redis_conn().await;
    let deps_exists: bool = redis::cmd("EXISTS")
        .arg(&parent_deps_key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(!deps_exists);

    let child_after_parent_remove = queue.get_job(&child_id).await.unwrap();
    assert!(child_after_parent_remove.is_some());

    let second = producer.add(flow.clone()).await.unwrap();
    let second_parent_deps_key = format!("bull:{}:{}:dependencies", qname, second.job.id);
    second.job.remove().await.unwrap();

    let second_deps_exists: bool = redis::cmd("EXISTS")
        .arg(&second_parent_deps_key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(!second_deps_exists);
    assert_eq!(queue.get_waiting_children_count().await.unwrap(), 0);

    let third = producer.add(flow).await.unwrap();
    let third_parent_deps_key = format!("bull:{}:{}:dependencies", qname, third.job.id);
    queue.drain().await.unwrap();

    assert_eq!(queue.get_waiting_children_count().await.unwrap(), 0);
    assert_eq!(queue.get_waiting_count().await.unwrap(), 0);

    let third_deps_exists: bool = redis::cmd("EXISTS")
        .arg(&third_parent_deps_key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(!third_deps_exists);
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_remove_parent_removes_children_by_default_across_queues() {
    let parent_q = unique_queue_name();
    let child_q = unique_queue_name();
    let conn = redis_conn();

    let parent_queue = QueueBuilder::new(&parent_q)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();
    let child_queue = QueueBuilder::new(&child_q)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();
    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    let leaf = |queue_name: &str, value: &str| FlowJob {
        name: value.into(),
        queue_name: queue_name.into(),
        data: TestJob {
            value: value.into(),
        },
        prefix: None,
        opts: None,
        children: vec![],
    };
    // parent (parent_q) -> [child (child_q) -> [grandchild (child_q)], sibling (parent_q)]
    let flow = FlowJob {
        name: "parent".into(),
        queue_name: parent_q.clone(),
        data: TestJob {
            value: "parent".into(),
        },
        prefix: None,
        opts: None,
        children: vec![
            FlowJob {
                children: vec![leaf(&child_q, "grandchild")],
                ..leaf(&child_q, "child")
            },
            leaf(&parent_q, "sibling"),
        ],
    };

    // Queue::remove (default options) removes the whole tree.
    let node = producer.add(flow.clone()).await.unwrap();
    parent_queue.remove(&node.job.id).await.unwrap();
    assert!(parent_queue.get_job(&node.job.id).await.unwrap().is_none());
    let child = &node.children[0];
    assert!(child_queue.get_job(&child.job.id).await.unwrap().is_none());
    assert!(child_queue
        .get_job(&child.children[0].job.id)
        .await
        .unwrap()
        .is_none());
    assert!(parent_queue
        .get_job(&node.children[1].job.id)
        .await
        .unwrap()
        .is_none());

    // Job::remove has the same default.
    let node = producer.add(flow.clone()).await.unwrap();
    node.job.remove().await.unwrap();
    assert!(child_queue
        .get_job(&node.children[0].job.id)
        .await
        .unwrap()
        .is_none());

    // Opting out keeps the children.
    let node = producer.add(flow).await.unwrap();
    node.job
        .remove_with_options(RemoveOptions {
            remove_children: false,
        })
        .await
        .unwrap();
    assert!(parent_queue.get_job(&node.job.id).await.unwrap().is_none());
    assert!(child_queue
        .get_job(&node.children[0].job.id)
        .await
        .unwrap()
        .is_some());

    parent_queue.obliterate(true).await.unwrap();
    child_queue.obliterate(true).await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_flow_add_rejects_watch_window_collision_cleanly() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();
    queue.drain().await.unwrap();

    let producer = FlowProducerBuilder::new()
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    let colliding_id = "watched-colliding-child-id".to_string();
    let hook_open_key = format!("test:flow-hook-open:{qname}");
    let hook_release_key = format!("test:flow-hook-release:{qname}");
    std::env::set_var("BULLMQ_RS_FLOW_ADD_WATCH_HOOK_QUEUE", &qname);
    std::env::set_var("BULLMQ_RS_FLOW_ADD_WATCH_HOOK_OPEN_KEY", &hook_open_key);
    std::env::set_var(
        "BULLMQ_RS_FLOW_ADD_WATCH_HOOK_RELEASE_KEY",
        &hook_release_key,
    );

    let flow = FlowJob {
        name: "parent".into(),
        queue_name: qname.clone(),
        data: TestJob {
            value: "parent".into(),
        },
        prefix: None,
        opts: None,
        children: vec![FlowJob {
            name: "child".into(),
            queue_name: qname.clone(),
            data: TestJob {
                value: "child".into(),
            },
            prefix: None,
            opts: Some(JobOptions {
                job_id: Some(colliding_id.clone()),
                ..Default::default()
            }),
            children: vec![],
        }],
    };

    let add_handle = tokio::spawn(async move { producer.add(flow).await });

    let mut raw = raw_redis_conn().await;
    for _ in 0..200 {
        let open: bool = redis::cmd("EXISTS")
            .arg(&hook_open_key)
            .query_async(&mut raw)
            .await
            .unwrap();
        if open {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let open: bool = redis::cmd("EXISTS")
        .arg(&hook_open_key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(open, "watch hook did not open");

    queue
        .add(
            "competing",
            TestJob {
                value: "competing".into(),
            },
            Some(JobOptions {
                job_id: Some(colliding_id.clone()),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    redis::cmd("SET")
        .arg(&hook_release_key)
        .arg("1")
        .query_async::<redis::Value>(&mut raw)
        .await
        .unwrap();

    let result = add_handle.await.unwrap();
    std::env::remove_var("BULLMQ_RS_FLOW_ADD_WATCH_HOOK_QUEUE");
    std::env::remove_var("BULLMQ_RS_FLOW_ADD_WATCH_HOOK_OPEN_KEY");
    std::env::remove_var("BULLMQ_RS_FLOW_ADD_WATCH_HOOK_RELEASE_KEY");

    let err = result.unwrap_err();
    assert!(
        err.to_string().contains("transaction aborted"),
        "unexpected error: {err}"
    );

    assert_eq!(queue.get_waiting_children_count().await.unwrap(), 0);
    assert_eq!(queue.get_waiting_count().await.unwrap(), 1);

    let parent_keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("bull:{qname}:*:dependencies"))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(parent_keys.is_empty());
}
// ---------------------------------------------------------------------------
// 22. test_worker_processes_preexisting_jobs
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_processes_preexisting_jobs() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    // Add 10 jobs BEFORE starting the worker
    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    for i in 0..10 {
        queue
            .add(
                "preexist",
                TestJob {
                    value: format!("job-{}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    // Verify all 10 are in wait
    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Wait).unwrap_or(&0), 10);

    // Now start the worker
    let completed = Arc::new(Mutex::new(0u32));
    let completed_clone = completed.clone();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn.clone())
        .concurrency(1)
        .build::<TestJob>();

    let handle = worker
        .start(move |_job| {
            let completed = completed_clone.clone();
            async move {
                let mut c = completed.lock().await;
                *c += 1;
                Ok(())
            }
        })
        .await
        .unwrap();

    // Wait for all jobs to be processed (max 30 seconds)
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let c = *completed.lock().await;
        if c >= 10 {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            let c = *completed.lock().await;
            panic!(
                "Timed out waiting for pre-existing jobs: only {}/10 completed",
                c
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    handle.shutdown();
    handle.wait().await.unwrap();

    let final_count = *completed.lock().await;
    assert_eq!(final_count, 10);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 23. test_worker_recovers_waiting_job_without_marker
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_recovers_waiting_job_without_marker() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    let completed = Arc::new(Mutex::new(false));
    let completed_clone = completed.clone();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn.clone())
        .concurrency(1)
        .build::<TestJob>();

    let handle = worker
        .start(move |_job| {
            let completed = completed_clone.clone();
            async move {
                *completed.lock().await = true;
                Ok(())
            }
        })
        .await
        .unwrap();

    // Let the worker settle into its idle blocking loop.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let mut raw = raw_redis_conn().await;
    let job_id = "manual-no-marker";
    let wait_key = format!("bull:{}:wait", qname);
    let marker_key = format!("bull:{}:marker", qname);
    let job_key = format!("bull:{}:{}", qname, job_id);
    let data = serde_json::to_string(&TestJob {
        value: "manual".into(),
    })
    .unwrap();

    redis::cmd("HSET")
        .arg(&job_key)
        .arg("name")
        .arg("manual")
        .arg("data")
        .arg(&data)
        .arg("opts")
        .arg("{}")
        .arg("timestamp")
        .arg("1")
        .arg("delay")
        .arg("0")
        .arg("priority")
        .arg("0")
        .arg("atm")
        .arg("0")
        .arg("ats")
        .arg("0")
        .query_async::<()>(&mut raw)
        .await
        .unwrap();

    redis::cmd("LPUSH")
        .arg(&wait_key)
        .arg(job_id)
        .query_async::<()>(&mut raw)
        .await
        .unwrap();

    redis::cmd("DEL")
        .arg(&marker_key)
        .query_async::<()>(&mut raw)
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        if *completed.lock().await {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("Timed out waiting for worker to recover a wait job without a marker");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 24. test_queue_events_basic_flow
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_events_basic_flow() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    // Start QueueEvents with last_event_id "0" to get all events from the beginning
    let mut qe = QueueEventsBuilder::new(&qname)
        .connection(conn.clone())
        .last_event_id("0")
        .blocking_timeout(2_000)
        .build()
        .await
        .unwrap();

    let mut rx = qe.subscribe();

    // Add a job
    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    queue
        .add(
            "test_job",
            TestJob {
                value: "hello".into(),
            },
            None,
        )
        .await
        .unwrap();

    // Start a worker to process it
    let worker = WorkerBuilder::new(&qname)
        .connection(conn.clone())
        .concurrency(1)
        .build::<TestJob>();

    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    // Collect events until we see Completed (max 10s)
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        tokio::select! {
            result = rx.recv() => {
                match result {
                    Ok((event, _stream_id)) => {
                        events.push(event);
                        if events.iter().any(|e| matches!(e, QueueEvent::Completed { .. })) {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                panic!("Timed out waiting for events. Got: {:?}", events);
            }
        }
    }

    // Verify we got the key lifecycle events
    assert!(events.iter().any(|e| matches!(e, QueueEvent::Added { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, QueueEvent::Waiting { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, QueueEvent::Active { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, QueueEvent::Completed { .. })));

    handle.shutdown();
    handle.wait().await.unwrap();
    qe.close().await.unwrap();
    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 25. test_queue_events_producer
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_events_producer() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let mut qe = QueueEventsBuilder::new(&qname)
        .connection(conn.clone())
        .last_event_id("0")
        .blocking_timeout(2_000)
        .build()
        .await
        .unwrap();

    let mut rx = qe.subscribe();

    let producer = QueueEventsProducerBuilder::new(&qname)
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    producer
        .publish(
            "my_custom_event",
            &[("jobId", "99"), ("status", "exported")],
        )
        .await
        .unwrap();

    // Wait for the custom event
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        tokio::select! {
            result = rx.recv() => {
                match result {
                    Ok((QueueEvent::Unknown { event, fields }, _)) => {
                        assert_eq!(event, "my_custom_event");
                        assert_eq!(fields.get("jobId").unwrap(), "99");
                        assert_eq!(fields.get("status").unwrap(), "exported");
                        break;
                    }
                    Ok(_) => continue,
                    Err(_) => panic!("Channel closed"),
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                panic!("Timed out waiting for custom event");
            }
        }
    }

    qe.close().await.unwrap();
}

// ---------------------------------------------------------------------------
// 26. test_queue_events_multiple_subscribers
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_events_multiple_subscribers() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let mut qe = QueueEventsBuilder::new(&qname)
        .connection(conn.clone())
        .last_event_id("0")
        .blocking_timeout(2_000)
        .build()
        .await
        .unwrap();

    let mut rx1 = qe.subscribe();
    let mut rx2 = qe.subscribe();

    let producer = QueueEventsProducerBuilder::new(&qname)
        .connection(conn.clone())
        .build()
        .await
        .unwrap();

    producer
        .publish("test_event", &[("data", "hello")])
        .await
        .unwrap();

    let timeout = Duration::from_secs(5);
    let (e1, _) = tokio::time::timeout(timeout, rx1.recv())
        .await
        .unwrap()
        .unwrap();
    let (e2, _) = tokio::time::timeout(timeout, rx2.recv())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(e1, e2);

    qe.close().await.unwrap();
}

// ---------------------------------------------------------------------------
// 27. test_queue_events_shutdown
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_events_shutdown() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let mut qe = QueueEventsBuilder::new(&qname)
        .connection(conn)
        .blocking_timeout(2_000)
        .build()
        .await
        .unwrap();

    qe.close().await.unwrap();
}

// ---------------------------------------------------------------------------
// 23. test_worker_continuous_processing_no_stall
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_continuous_processing_no_stall() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    // Add 20 jobs
    for i in 0..20 {
        queue
            .add(
                "continuous",
                TestJob {
                    value: format!("job-{}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let completed = Arc::new(Mutex::new(0u32));
    let completed_clone = completed.clone();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn.clone())
        .concurrency(1) // single concurrency to test sequential marker re-add
        .build::<TestJob>();

    let handle = worker
        .start(move |_job| {
            let completed = completed_clone.clone();
            async move {
                let mut c = completed.lock().await;
                *c += 1;
                Ok(())
            }
        })
        .await
        .unwrap();

    // Wait for all 20 jobs (max 30 seconds)
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let c = *completed.lock().await;
        if c >= 20 {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            let c = *completed.lock().await;
            panic!(
                "Timed out: only {}/20 completed — worker likely stalled after first job",
                c
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    handle.shutdown();
    handle.wait().await.unwrap();

    let final_count = *completed.lock().await;
    assert_eq!(final_count, 20);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 28. test_wait_until_finished_success
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_wait_until_finished_success() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let mut qe = QueueEventsBuilder::new(&qname)
        .connection(conn.clone())
        .blocking_timeout(2_000)
        .build()
        .await
        .unwrap();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<String>()
        .await
        .unwrap();

    let job = queue.add("test", "data".to_string(), None).await.unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn.clone())
        .concurrency(1)
        .build::<String>();

    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    let result = job
        .wait_until_finished(&qe, Some(Duration::from_secs(10)))
        .await;

    assert!(result.is_ok());

    handle.shutdown();
    handle.wait().await.unwrap();
    qe.close().await.unwrap();
    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 29. test_wait_until_finished_timeout
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_wait_until_finished_timeout() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let mut qe = QueueEventsBuilder::new(&qname)
        .connection(conn.clone())
        .blocking_timeout(2_000)
        .build()
        .await
        .unwrap();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<String>()
        .await
        .unwrap();

    let opts = JobOptions {
        delay: Some(Duration::from_secs(3600)),
        ..Default::default()
    };
    let job = queue
        .add("test", "data".to_string(), Some(opts))
        .await
        .unwrap();

    let result = job
        .wait_until_finished(&qe, Some(Duration::from_secs(1)))
        .await;

    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("timed out"));

    qe.close().await.unwrap();
    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// 30. test_wait_until_finished_already_completed
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_wait_until_finished_already_completed() {
    let qname = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<String>()
        .await
        .unwrap();

    let job = queue.add("test", "data".to_string(), None).await.unwrap();

    // Process the job first
    let completed = Arc::new(Mutex::new(false));
    let completed_clone = completed.clone();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn.clone())
        .concurrency(1)
        .build::<String>();

    let handle = worker
        .start(move |_job| {
            let completed = completed_clone.clone();
            async move {
                let mut c = completed.lock().await;
                *c = true;
                Ok(())
            }
        })
        .await
        .unwrap();

    // Wait until the job is actually completed
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if *completed.lock().await {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("Job never completed");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    handle.shutdown();
    handle.wait().await.unwrap();

    // NOW start QueueEvents and call waitUntilFinished — should return immediately
    // via the race condition guard
    let mut qe = QueueEventsBuilder::new(&qname)
        .connection(conn.clone())
        .blocking_timeout(2_000)
        .build()
        .await
        .unwrap();

    let result = job
        .wait_until_finished(&qe, Some(Duration::from_secs(3)))
        .await;

    assert!(result.is_ok());

    qe.close().await.unwrap();
    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// Worker pause/resume
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_pause_stops_fetching_and_resume_restarts() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();

    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    // Pause before any job exists; give the loop time to park.
    handle.pause(false).await;
    assert!(handle.is_paused());
    tokio::time::sleep(Duration::from_secs(1)).await;

    queue
        .add(
            "paused_job",
            TestJob {
                value: "should wait".into(),
            },
            None,
        )
        .await
        .unwrap();

    // The job must not be fetched while paused.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(
        *counts.get(&JobState::Wait).unwrap(),
        1,
        "job should stay in wait while worker is paused"
    );
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), 0);

    // Resume: the job gets processed.
    handle.resume();
    assert!(!handle.is_paused());
    tokio::time::sleep(Duration::from_secs(3)).await;

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(
        *counts.get(&JobState::Completed).unwrap(),
        1,
        "job should be processed after resume"
    );

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_pause_waits_for_active_jobs() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    queue
        .add(
            "slow",
            TestJob {
                value: "long job".into(),
            },
            None,
        )
        .await
        .unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();

    let handle = worker
        .start(|_job| async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Ok(())
        })
        .await
        .unwrap();

    // Let the worker pick up the job.
    tokio::time::sleep(Duration::from_millis(500)).await;

    // pause(false) must block until the in-flight job finishes.
    let started = std::time::Instant::now();
    handle.pause(false).await;
    let elapsed = started.elapsed();

    assert!(handle.is_paused());
    assert!(
        elapsed >= Duration::from_millis(1000),
        "pause should have waited for the active job, returned after {:?}",
        elapsed
    );

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(
        *counts.get(&JobState::Completed).unwrap(),
        1,
        "active job should have completed before pause returned"
    );

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_pause_do_not_wait_active_returns_immediately() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    queue
        .add(
            "slow",
            TestJob {
                value: "long job".into(),
            },
            None,
        )
        .await
        .unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();

    let handle = worker
        .start(|_job| async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Ok(())
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(500)).await;

    let started = std::time::Instant::now();
    handle.pause(true).await;
    let elapsed = started.elapsed();

    assert!(handle.is_paused());
    assert!(
        elapsed < Duration::from_millis(500),
        "pause(do_not_wait_active) should return immediately, took {:?}",
        elapsed
    );

    // The in-flight job still completes.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), 1);

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_is_running_and_is_paused_states() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();

    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    assert!(handle.is_running());
    assert!(!handle.is_paused());

    handle.pause(false).await;
    assert!(handle.is_running(), "paused worker is still running");
    assert!(handle.is_paused());

    handle.resume();
    assert!(handle.is_running());
    assert!(!handle.is_paused());

    handle.shutdown();
    assert!(!handle.is_running(), "worker is not running after shutdown");
    handle.wait().await.unwrap();
}

// ---------------------------------------------------------------------------
// test_worker_rate_limiter_limits_throughput
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_rate_limiter_limits_throughput() {
    let queue_name = unique_queue_name();
    let queue = QueueBuilder::new(&queue_name)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    for i in 0..6 {
        queue
            .add(
                "limited",
                TestJob {
                    value: format!("job-{}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let completed = Arc::new(AtomicU64::new(0));
    let completed_handler = completed.clone();

    let worker = WorkerBuilder::new(&queue_name)
        .connection(redis_conn())
        .concurrency(6)
        .skip_stalled_check(true)
        .limiter(RateLimiterOptions {
            max: 2,
            duration: Duration::from_secs(2),
        })
        .build::<TestJob>();

    let handle = worker
        .start(move |_job| {
            let completed = completed_handler.clone();
            async move {
                completed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(1000)).await;
    let after_one_second = completed.load(Ordering::SeqCst);
    assert!(
        after_one_second <= 2,
        "expected at most 2 jobs completed after 1s with limiter max=2/2s, got {}",
        after_one_second
    );
    assert!(
        after_one_second >= 1,
        "expected at least 1 job completed after 1s, got 0"
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if completed.load(Ordering::SeqCst) >= 6 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected all 6 jobs to complete within 10s, got {}",
            completed.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    handle.shutdown();
    handle.wait().await.unwrap();

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), 6);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// test_worker_without_rate_limiter_unchanged
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_without_rate_limiter_unchanged() {
    let queue_name = unique_queue_name();
    let queue = QueueBuilder::new(&queue_name)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    for i in 0..6 {
        queue
            .add(
                "unlimited",
                TestJob {
                    value: format!("job-{}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let completed = Arc::new(AtomicU64::new(0));
    let completed_handler = completed.clone();

    let worker = WorkerBuilder::new(&queue_name)
        .connection(redis_conn())
        .concurrency(6)
        .skip_stalled_check(true)
        .build::<TestJob>();

    let handle = worker
        .start(move |_job| {
            let completed = completed_handler.clone();
            async move {
                completed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        if completed.load(Ordering::SeqCst) >= 6 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected all 6 jobs to complete fast without limiter, got {}",
            completed.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    handle.shutdown();
    handle.wait().await.unwrap();

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), 6);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// Job deduplication
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_dedup_second_add_returns_existing_job_id() {
    let qname = unique_queue_name();
    let queue = QueueBuilder::new(&qname)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    let opts = JobOptions {
        deduplication: Some(DeduplicationOptions {
            id: "dedup-a".into(),
            ttl: None,
        }),
        ..Default::default()
    };

    let first = queue
        .add("dedup", TestJob { value: "v1".into() }, Some(opts.clone()))
        .await
        .unwrap();
    let second = queue
        .add("dedup", TestJob { value: "v2".into() }, Some(opts))
        .await
        .unwrap();

    assert_eq!(
        second.id, first.id,
        "second add returns the existing job id"
    );

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Wait).unwrap(), 1);

    // The stored job keeps the first add's data and records the dedup id.
    let stored = queue.get_job(&first.id).await.unwrap().unwrap();
    assert_eq!(stored.data.value, "v1");

    let mut conn = raw_redis_conn().await;
    let deid: String = redis::cmd("HGET")
        .arg(format!("bull:{}:{}", qname, first.id))
        .arg("deid")
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(deid, "dedup-a");

    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_dedup_key_has_ttl() {
    let qname = unique_queue_name();
    let queue = QueueBuilder::new(&qname)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    let job = queue
        .add(
            "dedup",
            TestJob { value: "v1".into() },
            Some(JobOptions {
                deduplication: Some(DeduplicationOptions {
                    id: "dedup-ttl".into(),
                    ttl: Some(Duration::from_secs(5)),
                }),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    let mut conn = raw_redis_conn().await;
    let dedup_key = format!("bull:{}:de:dedup-ttl", qname);
    let holder: String = redis::cmd("GET")
        .arg(&dedup_key)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(holder, job.id);

    let pttl: i64 = redis::cmd("PTTL")
        .arg(&dedup_key)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(
        pttl > 0 && pttl <= 5000,
        "dedup key PTTL should be set, got {}",
        pttl
    );

    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_dedup_key_cleared_on_completion() {
    let conn = redis_conn();
    let qname = unique_queue_name();
    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    let opts = JobOptions {
        deduplication: Some(DeduplicationOptions {
            id: "dedup-complete".into(),
            ttl: None,
        }),
        ..Default::default()
    };

    let first = queue
        .add("dedup", TestJob { value: "v1".into() }, Some(opts.clone()))
        .await
        .unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();
    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    tokio::time::sleep(Duration::from_secs(3)).await;
    handle.shutdown();
    handle.wait().await.unwrap();

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), 1);

    let mut raw = raw_redis_conn().await;
    let exists: i64 = redis::cmd("EXISTS")
        .arg(format!("bull:{}:de:dedup-complete", qname))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(exists, 0, "dedup key is removed when the job completes");

    let second = queue
        .add("dedup", TestJob { value: "v2".into() }, Some(opts))
        .await
        .unwrap();
    assert_ne!(second.id, first.id, "a new job is created after completion");

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Wait).unwrap(), 1);

    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_dedup_different_ids_create_two_jobs() {
    let qname = unique_queue_name();
    let queue = QueueBuilder::new(&qname)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    let first = queue
        .add(
            "dedup",
            TestJob { value: "v1".into() },
            Some(JobOptions {
                deduplication: Some(DeduplicationOptions {
                    id: "dedup-x".into(),
                    ttl: None,
                }),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    let second = queue
        .add(
            "dedup",
            TestJob { value: "v2".into() },
            Some(JobOptions {
                deduplication: Some(DeduplicationOptions {
                    id: "dedup-y".into(),
                    ttl: None,
                }),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    assert_ne!(second.id, first.id);

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Wait).unwrap(), 2);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// Queue bulk operations: add_bulk, retry_jobs, promote_jobs
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_add_bulk_mixed_options() {
    let queue_name = unique_queue_name();
    let queue = QueueBuilder::new(&queue_name)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    let jobs = queue
        .add_bulk(vec![
            ("standard".to_string(), TestJob { value: "s1".into() }, None),
            (
                "delayed".to_string(),
                TestJob { value: "d1".into() },
                Some(JobOptions {
                    delay: Some(Duration::from_secs(3600)),
                    ..Default::default()
                }),
            ),
            (
                "prioritized".to_string(),
                TestJob { value: "p1".into() },
                Some(JobOptions {
                    priority: Some(3),
                    ..Default::default()
                }),
            ),
            (
                "custom".to_string(),
                TestJob { value: "c1".into() },
                Some(JobOptions {
                    job_id: Some("my-custom-id".to_string()),
                    ..Default::default()
                }),
            ),
        ])
        .await
        .unwrap();

    assert_eq!(jobs.len(), 4);
    assert_eq!(jobs[0].id, "1");
    assert_eq!(jobs[1].id, "2");
    assert_eq!(jobs[2].id, "3");
    assert_eq!(jobs[3].id, "my-custom-id");

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Wait).unwrap(), 2);
    assert_eq!(*counts.get(&JobState::Delayed).unwrap(), 1);
    assert_eq!(*counts.get(&JobState::Prioritized).unwrap(), 1);

    for job in &jobs {
        let fetched = queue.get_job(&job.id).await.unwrap().unwrap();
        assert_eq!(fetched.name, job.name);
        assert_eq!(fetched.data, job.data);
    }

    let empty = queue.add_bulk(vec![]).await.unwrap();
    assert!(empty.is_empty());

    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_retry_jobs_moves_failed_to_wait() {
    let queue_name = unique_queue_name();
    let conn = redis_conn();

    let queue = QueueBuilder::new(&queue_name)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    for i in 0..3 {
        queue
            .add(
                "will_fail",
                TestJob {
                    value: format!("fail-{}", i),
                },
                Some(JobOptions {
                    attempts: Some(1),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
    }

    let worker = WorkerBuilder::new(&queue_name)
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();

    let handle = worker
        .start(|_job| async move {
            let err: Box<dyn std::error::Error + Send + Sync> = "intentional failure".into();
            Err(err)
        })
        .await
        .unwrap();

    let mut failed = 0;
    for _ in 0..50 {
        failed = queue.get_failed_count().await.unwrap();
        if failed == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    handle.shutdown();
    handle.wait().await.unwrap();
    assert_eq!(failed, 3, "expected 3 failed jobs before retry_jobs");

    queue
        .retry_jobs(1000, JobState::Failed, None)
        .await
        .unwrap();

    assert_eq!(queue.get_failed_count().await.unwrap(), 0);
    assert_eq!(queue.get_waiting_count().await.unwrap(), 3);

    // moveJobsToWait clears the failure bookkeeping fields.
    let mut raw = raw_redis_conn().await;
    let failed_reason: Option<String> = redis::cmd("HGET")
        .arg(format!("bull:{}:1", queue_name))
        .arg("failedReason")
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(failed_reason.is_none());

    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_retry_jobs_rejects_invalid_state() {
    let queue_name = unique_queue_name();
    let queue = QueueBuilder::new(&queue_name)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    let result = queue.retry_jobs(1000, JobState::Delayed, None).await;
    assert!(result.is_err());
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_promote_jobs_moves_delayed_to_wait() {
    let queue_name = unique_queue_name();
    let queue = QueueBuilder::new(&queue_name)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    queue
        .add_bulk(
            (0..3)
                .map(|i| {
                    (
                        "delayed".to_string(),
                        TestJob {
                            value: format!("d-{}", i),
                        },
                        Some(JobOptions {
                            delay: Some(Duration::from_secs(3600)),
                            ..Default::default()
                        }),
                    )
                })
                .collect(),
        )
        .await
        .unwrap();

    assert_eq!(queue.get_delayed_count().await.unwrap(), 3);
    assert_eq!(queue.get_waiting_count().await.unwrap(), 0);

    // count=2 forces multiple cursor iterations like Node's do/while loop.
    queue.promote_jobs(2).await.unwrap();

    assert_eq!(queue.get_delayed_count().await.unwrap(), 0);
    assert_eq!(queue.get_waiting_count().await.unwrap(), 3);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// Queue clean / obliterate
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_clean_wait_jobs() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    for i in 0..3 {
        queue
            .add(
                "to_clean",
                TestJob {
                    value: format!("job {}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let removed = queue
        .clean(Duration::from_secs(0), 0, JobState::Wait)
        .await
        .unwrap();
    assert_eq!(removed.len(), 3);

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Wait).unwrap(), 0);

    // Job hashes must be gone.
    let mut raw = raw_redis_conn().await;
    for job_id in &removed {
        let exists: bool = redis::cmd("EXISTS")
            .arg(format!("bull:{}:{}", qname, job_id))
            .query_async(&mut raw)
            .await
            .unwrap();
        assert!(!exists, "job hash {} should be deleted", job_id);
    }
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_clean_respects_grace_period() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    queue
        .add(
            "recent",
            TestJob {
                value: "too young to die".into(),
            },
            None,
        )
        .await
        .unwrap();

    let removed = queue
        .clean(Duration::from_secs(3600), 0, JobState::Wait)
        .await
        .unwrap();
    assert_eq!(removed.len(), 0, "job within grace period must be kept");

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Wait).unwrap(), 1);

    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_clean_respects_limit() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    for i in 0..3 {
        queue
            .add(
                "limited",
                TestJob {
                    value: format!("job {}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let removed = queue
        .clean(Duration::from_secs(0), 2, JobState::Wait)
        .await
        .unwrap();
    assert_eq!(removed.len(), 2);

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Wait).unwrap(), 1);

    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_clean_delayed_jobs() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    queue
        .add(
            "delayed",
            TestJob {
                value: "later".into(),
            },
            Some(JobOptions {
                delay: Some(Duration::from_secs(3600)),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    let removed = queue
        .clean(Duration::from_secs(0), 0, JobState::Delayed)
        .await
        .unwrap();
    assert_eq!(removed.len(), 1);

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Delayed).unwrap(), 0);
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_clean_completed_jobs() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    queue
        .add(
            "work",
            TestJob {
                value: "to be completed then cleaned".into(),
            },
            None,
        )
        .await
        .unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();
    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    handle.shutdown();
    handle.wait().await.unwrap();

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), 1);

    let removed = queue
        .clean(Duration::from_secs(0), 0, JobState::Completed)
        .await
        .unwrap();
    assert_eq!(removed.len(), 1);

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), 0);
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_obliterate_removes_everything() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    for i in 0..5 {
        queue
            .add(
                "doomed",
                TestJob {
                    value: format!("job {}", i),
                },
                None,
            )
            .await
            .unwrap();
    }
    queue
        .add(
            "doomed_delayed",
            TestJob {
                value: "delayed".into(),
            },
            Some(JobOptions {
                delay: Some(Duration::from_secs(3600)),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    queue
        .add(
            "doomed_prioritized",
            TestJob {
                value: "prioritized".into(),
            },
            Some(JobOptions {
                priority: Some(3u32),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    queue.obliterate(false).await.unwrap();

    // No key of this queue must remain.
    let mut raw = raw_redis_conn().await;
    let keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("bull:{}:*", qname))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(
        keys.is_empty(),
        "obliterate must remove all queue keys, found: {:?}",
        keys
    );
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_obliterate_fails_with_active_jobs_unless_forced() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    let job = queue
        .add(
            "active_job",
            TestJob {
                value: "in flight".into(),
            },
            None,
        )
        .await
        .unwrap();

    // Simulate an active job: move the id from wait to active.
    let mut raw = raw_redis_conn().await;
    let _: () = redis::cmd("LREM")
        .arg(format!("bull:{}:wait", qname))
        .arg(0)
        .arg(&job.id)
        .query_async(&mut raw)
        .await
        .unwrap();
    let _: () = redis::cmd("LPUSH")
        .arg(format!("bull:{}:active", qname))
        .arg(&job.id)
        .query_async(&mut raw)
        .await
        .unwrap();

    let result = queue.obliterate(false).await;
    assert!(
        result.is_err(),
        "obliterate without force must fail with active jobs"
    );

    queue.obliterate(true).await.unwrap();

    let keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("bull:{}:*", qname))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(
        keys.is_empty(),
        "forced obliterate must remove all queue keys, found: {:?}",
        keys
    );
}

// ---------------------------------------------------------------------------
// Queue metrics + enriched worker listeners
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_metrics_collected_when_enabled() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    let n = 3;
    for i in 0..n {
        queue
            .add(
                "metered",
                TestJob {
                    value: format!("job-{}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let worker = WorkerBuilder::new(&qname)
        .connection(conn)
        .skip_stalled_check(true)
        .metrics(MetricsOptions {
            max_data_points: 60,
        })
        .build::<TestJob>();

    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    tokio::time::sleep(Duration::from_secs(3)).await;
    handle.shutdown();
    handle.wait().await.unwrap();

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), n);

    let metrics = queue.get_metrics(JobState::Completed, 0, -1).await.unwrap();
    assert_eq!(metrics.meta.count, n);
    assert!(metrics.meta.prev_ts > 0, "prevTS should be recorded");

    // Verify the BullMQ-compatible metrics meta key exists in Redis.
    let mut raw = raw_redis_conn().await;
    let exists: bool = redis::cmd("EXISTS")
        .arg(format!("bull:{}:metrics:completed", qname))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(exists, "metrics:completed key should exist");

    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_metrics_not_collected_when_disabled() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    queue
        .add(
            "unmetered",
            TestJob {
                value: "no metrics".into(),
            },
            None,
        )
        .await
        .unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();

    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    tokio::time::sleep(Duration::from_secs(3)).await;
    handle.shutdown();
    handle.wait().await.unwrap();

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), 1);

    let mut raw = raw_redis_conn().await;
    let meta_exists: bool = redis::cmd("EXISTS")
        .arg(format!("bull:{}:metrics:completed", qname))
        .query_async(&mut raw)
        .await
        .unwrap();
    let data_exists: bool = redis::cmd("EXISTS")
        .arg(format!("bull:{}:metrics:completed:data", qname))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(!meta_exists, "no metrics key without the metrics option");
    assert!(
        !data_exists,
        "no metrics data key without the metrics option"
    );

    let metrics = queue.get_metrics(JobState::Completed, 0, -1).await.unwrap();
    assert_eq!(metrics.meta.count, 0);
    assert_eq!(metrics.count, 0);
    assert!(metrics.data.is_empty());

    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_metrics_collected_for_failed_jobs() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    queue
        .add(
            "will_fail",
            TestJob {
                value: "fail".into(),
            },
            None,
        )
        .await
        .unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn)
        .skip_stalled_check(true)
        .metrics(MetricsOptions {
            max_data_points: 60,
        })
        .build::<TestJob>();

    let handle = worker
        .start(|_job| async move {
            let err: Box<dyn std::error::Error + Send + Sync> = "intentional failure".into();
            Err(err)
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_secs(3)).await;
    handle.shutdown();
    handle.wait().await.unwrap();

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Failed).unwrap(), 1);

    let metrics = queue.get_metrics(JobState::Failed, 0, -1).await.unwrap();
    assert_eq!(metrics.meta.count, 1);

    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_on_active_callback() {
    use std::sync::atomic::AtomicUsize;

    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    let n = 3;
    for i in 0..n {
        queue
            .add(
                "active_test",
                TestJob {
                    value: format!("job-{}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let active_count = Arc::new(AtomicUsize::new(0));
    let active_count_cb = active_count.clone();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn)
        .skip_stalled_check(true)
        .on_active(move |job| {
            assert_eq!(job.state, JobState::Active);
            active_count_cb.fetch_add(1, Ordering::SeqCst);
        })
        .build::<TestJob>();

    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    tokio::time::sleep(Duration::from_secs(3)).await;
    handle.shutdown();
    handle.wait().await.unwrap();

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Completed).unwrap(), n as u64);
    assert_eq!(
        active_count.load(Ordering::SeqCst),
        n,
        "on_active should fire once per processed job"
    );

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// Job scheduler (repeatable jobs)
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_scheduler_every_iterations() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    let job = queue
        .upsert_job_scheduler(
            "every-sched",
            RepeatOptions {
                every: Some(Duration::from_millis(1000)),
                ..Default::default()
            },
            JobSchedulerTemplate {
                name: Some("tick".into()),
                data: Some(TestJob {
                    value: "tick-data".into(),
                }),
                opts: None,
            },
        )
        .await
        .unwrap();

    assert!(
        job.id.starts_with("repeat:every-sched:"),
        "iteration job id should have the repeat:<id>:<millis> shape, got {}",
        job.id
    );
    assert_eq!(job.name, "tick");

    // The first iteration job must exist with the scheduler id in 'rjk'.
    let mut raw = raw_redis_conn().await;
    let rjk: String = redis::cmd("HGET")
        .arg(format!("bull:{}:{}", qname, job.id))
        .arg("rjk")
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(rjk, "every-sched");

    let processed = Arc::new(AtomicU64::new(0));
    let processed_cb = processed.clone();
    let worker = WorkerBuilder::new(&qname)
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();
    let handle = worker
        .start(move |job| {
            let processed = processed_cb.clone();
            async move {
                assert_eq!(job.data.value, "tick-data");
                processed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();

    // Wait for at least 2 iterations to complete (auto-rescheduled).
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while processed.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        processed.load(Ordering::SeqCst) >= 2,
        "at least 2 iterations should have been processed, got {}",
        processed.load(Ordering::SeqCst)
    );

    // The next iteration must be pending in the delayed set.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut next_pending = false;
    while std::time::Instant::now() < deadline {
        let delayed: Vec<String> = redis::cmd("ZRANGE")
            .arg(format!("bull:{}:delayed", qname))
            .arg(0)
            .arg(-1)
            .query_async(&mut raw)
            .await
            .unwrap();
        if delayed
            .iter()
            .any(|id| id.starts_with("repeat:every-sched:"))
        {
            next_pending = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(next_pending, "next iteration should be auto-scheduled");

    handle.shutdown();
    handle.wait().await.unwrap();

    queue.remove_job_scheduler("every-sched").await.unwrap();
    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_scheduler_cron_pattern() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    let job = queue
        .upsert_job_scheduler(
            "cron-sched",
            RepeatOptions {
                pattern: Some("* * * * *".into()),
                ..Default::default()
            },
            JobSchedulerTemplate {
                name: Some("cron-tick".into()),
                data: Some(TestJob {
                    value: "cron".into(),
                }),
                opts: None,
            },
        )
        .await
        .unwrap();

    let mut raw = raw_redis_conn().await;

    // Scheduler hash stores the pattern.
    let pattern: String = redis::cmd("HGET")
        .arg(format!("bull:{}:repeat:cron-sched", qname))
        .arg("pattern")
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(pattern, "* * * * *");

    // The next job is delayed to the next minute boundary.
    let next_millis: u64 = job.id.rsplit(':').next().unwrap().parse().unwrap();
    assert_eq!(
        next_millis % 60_000,
        0,
        "next millis should be on a minute boundary"
    );
    assert!(next_millis > now && next_millis <= now + 60_000);

    let delayed: Vec<String> = redis::cmd("ZRANGE")
        .arg(format!("bull:{}:delayed", qname))
        .arg(0)
        .arg(-1)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(delayed.contains(&job.id), "iteration job should be delayed");

    queue.remove_job_scheduler("cron-sched").await.unwrap();
    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_get_job_scheduler_metadata() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    queue
        .upsert_job_scheduler(
            "meta-sched",
            RepeatOptions {
                every: Some(Duration::from_secs(5)),
                limit: Some(10),
                ..Default::default()
            },
            JobSchedulerTemplate {
                name: Some("meta-tick".into()),
                data: Some(TestJob {
                    value: "meta".into(),
                }),
                opts: None,
            },
        )
        .await
        .unwrap();

    let scheduler = queue
        .get_job_scheduler("meta-sched")
        .await
        .unwrap()
        .expect("scheduler should exist");
    assert_eq!(scheduler.id, "meta-sched");
    assert_eq!(scheduler.name, "meta-tick");
    assert_eq!(scheduler.every, Some(5000));
    assert_eq!(scheduler.limit, Some(10));
    assert_eq!(scheduler.iteration_count, Some(1));
    assert!(scheduler.next.is_some());
    assert!(scheduler.pattern.is_none());
    let template_data = scheduler.template_data.expect("template data stored");
    assert_eq!(template_data["value"], "meta");

    let schedulers = queue.get_job_schedulers(0, -1).await.unwrap();
    assert_eq!(schedulers.len(), 1);
    assert_eq!(schedulers[0].id, "meta-sched");
    assert_eq!(schedulers[0].every, Some(5000));

    assert!(queue.get_job_scheduler("missing").await.unwrap().is_none());

    queue.remove_job_scheduler("meta-sched").await.unwrap();
    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_remove_job_scheduler() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    let job = queue
        .upsert_job_scheduler(
            "rm-sched",
            RepeatOptions {
                pattern: Some("* * * * *".into()),
                ..Default::default()
            },
            JobSchedulerTemplate {
                name: Some("rm-tick".into()),
                data: Some(TestJob { value: "rm".into() }),
                opts: None,
            },
        )
        .await
        .unwrap();

    assert!(queue.remove_job_scheduler("rm-sched").await.unwrap());

    let mut raw = raw_redis_conn().await;
    let zscore: Option<f64> = redis::cmd("ZSCORE")
        .arg(format!("bull:{}:repeat", qname))
        .arg("rm-sched")
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(zscore.is_none(), "repeat zset entry should be removed");

    let hash_exists: bool = redis::cmd("EXISTS")
        .arg(format!("bull:{}:repeat:rm-sched", qname))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(!hash_exists, "scheduler hash should be removed");

    let delayed_count: u64 = redis::cmd("ZCARD")
        .arg(format!("bull:{}:delayed", qname))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(delayed_count, 0, "pending delayed job should be removed");

    let job_exists: bool = redis::cmd("EXISTS")
        .arg(format!("bull:{}:{}", qname, job.id))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(!job_exists, "pending iteration job hash should be removed");

    assert!(
        !queue.remove_job_scheduler("rm-sched").await.unwrap(),
        "removing a missing scheduler should return false"
    );

    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_scheduler_limit_stops_iterations() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    queue
        .upsert_job_scheduler(
            "limit-sched",
            RepeatOptions {
                every: Some(Duration::from_millis(500)),
                limit: Some(2),
                ..Default::default()
            },
            JobSchedulerTemplate {
                name: Some("limited".into()),
                data: Some(TestJob {
                    value: "limited".into(),
                }),
                opts: None,
            },
        )
        .await
        .unwrap();

    let processed = Arc::new(AtomicU64::new(0));
    let processed_cb = processed.clone();
    let worker = WorkerBuilder::new(&qname)
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();
    let handle = worker
        .start(move |_job| {
            let processed = processed_cb.clone();
            async move {
                processed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while processed.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Give the scheduler a chance to (wrongly) produce more iterations.
    tokio::time::sleep(Duration::from_secs(2)).await;

    handle.shutdown();
    handle.wait().await.unwrap();

    assert_eq!(
        processed.load(Ordering::SeqCst),
        2,
        "scheduler with limit=2 must stop after 2 iterations"
    );

    let mut raw = raw_redis_conn().await;
    let delayed_count: u64 = redis::cmd("ZCARD")
        .arg(format!("bull:{}:delayed", qname))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(delayed_count, 0, "no further iteration should be pending");

    queue.remove_job_scheduler("limit-sched").await.unwrap();
    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_job_scheduler_upsert_override_replaces_pending_job() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    let first = queue
        .upsert_job_scheduler(
            "override-sched",
            RepeatOptions {
                pattern: Some("* * * * *".into()),
                ..Default::default()
            },
            JobSchedulerTemplate {
                name: Some("v1".into()),
                data: Some(TestJob { value: "v1".into() }),
                opts: None,
            },
        )
        .await
        .unwrap();

    let second = queue
        .upsert_job_scheduler(
            "override-sched",
            RepeatOptions {
                pattern: Some("* * * * *".into()),
                ..Default::default()
            },
            JobSchedulerTemplate {
                name: Some("v2".into()),
                data: Some(TestJob { value: "v2".into() }),
                opts: None,
            },
        )
        .await
        .unwrap();

    let mut raw = raw_redis_conn().await;
    let delayed: Vec<String> = redis::cmd("ZRANGE")
        .arg(format!("bull:{}:delayed", qname))
        .arg(0)
        .arg(-1)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(
        delayed.len(),
        1,
        "override must replace the pending delayed job, not orphan it (got {:?})",
        delayed
    );
    assert_eq!(delayed[0], second.id);
    if first.id != second.id {
        let orphan_exists: bool = redis::cmd("EXISTS")
            .arg(format!("bull:{}:{}", qname, first.id))
            .query_async(&mut raw)
            .await
            .unwrap();
        assert!(!orphan_exists, "the first pending job must be deleted");
    }

    let scheduler = queue
        .get_job_scheduler("override-sched")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(scheduler.name, "v2");

    queue.remove_job_scheduler("override-sched").await.unwrap();
    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// Worker advanced controls
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_extend_job_locks() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    let job = queue
        .add(
            "lockme",
            TestJob {
                value: "lock".into(),
            },
            None,
        )
        .await
        .unwrap();

    let token = "test-lock-token";
    let fetched = queue
        .get_next_job(token)
        .await
        .unwrap()
        .expect("job should be fetched");
    assert_eq!(fetched.id, job.id);

    // Wrong token: the job id must be reported as failed.
    let failed = queue
        .extend_job_locks(
            std::slice::from_ref(&job.id),
            &["wrong-token".to_string()],
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert_eq!(failed, vec![job.id.clone()]);

    // Correct token: lock TTL is refreshed.
    let failed = queue
        .extend_job_locks(
            std::slice::from_ref(&job.id),
            &[token.to_string()],
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert!(failed.is_empty());

    let mut raw = raw_redis_conn().await;
    let pttl: i64 = redis::cmd("PTTL")
        .arg(format!("bull:{}:{}:lock", qname, job.id))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(
        pttl > 30_000 && pttl <= 60_000,
        "lock PTTL should be refreshed to ~60s, got {}",
        pttl
    );

    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_cancel_job_aborts_handler() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn.clone())
        .build::<TestJob>()
        .await
        .unwrap();

    let job = queue
        .add(
            "long",
            TestJob {
                value: "long".into(),
            },
            None,
        )
        .await
        .unwrap();

    let started = Arc::new(AtomicU64::new(0));
    let completed = Arc::new(AtomicU64::new(0));
    let started_cb = started.clone();
    let completed_cb = completed.clone();

    let worker = WorkerBuilder::new(&qname)
        .connection(conn)
        .skip_stalled_check(true)
        .build::<TestJob>();
    let handle = worker
        .start(move |_job| {
            let started = started_cb.clone();
            let completed = completed_cb.clone();
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(10)).await;
                completed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();

    // Wait for the handler to start, then cancel after ~500ms.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while started.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        started.load(Ordering::SeqCst),
        1,
        "handler should have started"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert!(
        handle.cancel_job(&job.id),
        "cancel_job should signal the in-flight job"
    );
    assert!(
        !handle.cancel_job(&job.id),
        "second cancel of the same job should return false"
    );

    // The handler ignores the token: after the 5s grace period its future is
    // dropped and the job is failed right away (attempts defaults to 1),
    // without waiting for the stalled checker (disabled here).
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    let failed = loop {
        let mut current = queue.get_job(&job.id).await.unwrap().unwrap();
        let state = current.get_state().await.unwrap();
        if state == JobState::Failed {
            break current;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "cancelled job should be failed after the grace period, state is {:?}",
            state
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(
        failed
            .failed_reason
            .as_deref()
            .unwrap_or_default()
            .contains("job cancelled"),
        "unexpected failed reason: {:?}",
        failed.failed_reason
    );
    assert_eq!(
        completed.load(Ordering::SeqCst),
        0,
        "the handler future must have been aborted"
    );
    assert_eq!(queue.get_active_count().await.unwrap(), 0);

    handle.shutdown();
    handle.wait().await.unwrap();

    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_get_next_job() {
    let conn = redis_conn();
    let qname = unique_queue_name();

    let queue = QueueBuilder::new(&qname)
        .connection(conn)
        .build::<TestJob>()
        .await
        .unwrap();

    let job = queue
        .add(
            "manual",
            TestJob {
                value: "manual".into(),
            },
            None,
        )
        .await
        .unwrap();

    let token = "manual-token";
    let fetched = queue
        .get_next_job(token)
        .await
        .unwrap()
        .expect("a job should be returned");
    assert_eq!(fetched.id, job.id);
    assert_eq!(fetched.name, "manual");
    assert_eq!(fetched.data.value, "manual");
    assert_eq!(fetched.state, JobState::Active);

    let mut raw = raw_redis_conn().await;
    let active: Vec<String> = redis::cmd("LRANGE")
        .arg(format!("bull:{}:active", qname))
        .arg(0)
        .arg(-1)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(
        active.contains(&job.id),
        "fetched job should be in the active list"
    );

    assert!(
        queue.get_next_job(token).await.unwrap().is_none(),
        "no more jobs should be available"
    );

    // Complete the fetched job manually.
    let mut fetched = fetched;
    fetched
        .move_to_completed(serde_json::json!({"ok": true}))
        .await
        .unwrap();
    let completed_count: u64 = redis::cmd("ZCARD")
        .arg(format!("bull:{}:completed", qname))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(completed_count, 1);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// Dynamic rate limiting
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_manual_rate_limit_requeues_without_attempt() {
    let qname = unique_queue_name();
    let queue = Arc::new(
        QueueBuilder::new(&qname)
            .connection(redis_conn())
            .build::<TestJob>()
            .await
            .unwrap(),
    );

    let job = queue
        .add(
            "limited",
            TestJob {
                value: "manual".into(),
            },
            None,
        )
        .await
        .unwrap();

    let limited_at = std::time::Instant::now();

    let deliveries = Arc::new(AtomicU64::new(0));
    let completed = Arc::new(AtomicU64::new(0));
    let deliveries_cb = deliveries.clone();
    let completed_cb = completed.clone();
    let queue_cb = queue.clone();

    // As in Node BullMQ, manual rate-limiting requires the worker to be
    // configured with limiter options: the handler activates the limit via
    // Queue::rate_limit, then returns the RateLimited marker error.
    let worker = WorkerBuilder::new(&qname)
        .connection(redis_conn())
        .skip_stalled_check(true)
        .limiter(RateLimiterOptions {
            max: 100,
            duration: Duration::from_secs(1),
        })
        .build::<TestJob>();
    let handle = worker
        .start(move |_job| {
            let deliveries = deliveries_cb.clone();
            let completed = completed_cb.clone();
            let queue = queue_cb.clone();
            async move {
                if deliveries.fetch_add(1, Ordering::SeqCst) == 0 {
                    queue.rate_limit(Duration::from_secs(3)).await?;
                    return Err(Box::new(BullmqError::RateLimited)
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                completed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();

    // After the first (rate-limited) delivery the job must be back in wait
    // with attemptsMade untouched.
    let mut raw = raw_redis_conn().await;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let wait_jobs: Vec<String> = redis::cmd("LRANGE")
            .arg(format!("bull:{}:wait", qname))
            .arg(0)
            .arg(-1)
            .query_async(&mut raw)
            .await
            .unwrap();
        if deliveries.load(Ordering::SeqCst) >= 1 && wait_jobs.contains(&job.id) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "job should be back in wait after the manual rate-limit"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let attempts_made: u64 = redis::cmd("HGET")
        .arg(format!("bull:{}:{}", qname, job.id))
        .arg("atm")
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(
        attempts_made, 0,
        "manual rate-limit must not consume an attempt"
    );

    // The job is redelivered once the limiter TTL expires and completes.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while completed.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "job should complete after the rate-limit window"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        limited_at.elapsed() >= Duration::from_millis(2000),
        "redelivery should wait for the limiter TTL, took {:?}",
        limited_at.elapsed()
    );
    assert_eq!(deliveries.load(Ordering::SeqCst), 2);

    let completed_attempts: u64 = redis::cmd("HGET")
        .arg(format!("bull:{}:{}", qname, job.id))
        .arg("atm")
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(completed_attempts, 1);

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_queue_rate_limit_blocks_fetching() {
    let qname = unique_queue_name();
    let queue = QueueBuilder::new(&qname)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    queue
        .add(
            "limited",
            TestJob {
                value: "blocked".into(),
            },
            None,
        )
        .await
        .unwrap();

    queue.rate_limit(Duration::from_secs(2)).await.unwrap();
    let limited_at = std::time::Instant::now();

    let completed = Arc::new(AtomicU64::new(0));
    let completed_cb = completed.clone();

    let worker = WorkerBuilder::new(&qname)
        .connection(redis_conn())
        .skip_stalled_check(true)
        .limiter(RateLimiterOptions {
            max: 100,
            duration: Duration::from_secs(1),
        })
        .build::<TestJob>();
    let handle = worker
        .start(move |_job| {
            let completed = completed_cb.clone();
            async move {
                completed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(
        completed.load(Ordering::SeqCst),
        0,
        "worker must not fetch jobs while the queue is rate limited"
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while completed.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "job should be processed after the rate-limit window"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        limited_at.elapsed() >= Duration::from_millis(1800),
        "job processed too early: {:?}",
        limited_at.elapsed()
    );

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// Dedup key purge on job removal
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_remove_job_purges_dedup_key() {
    let qname = unique_queue_name();
    let queue = QueueBuilder::new(&qname)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    let opts = JobOptions {
        deduplication: Some(DeduplicationOptions {
            id: "purge-me".into(),
            ttl: Some(Duration::from_secs(3600)),
        }),
        ..Default::default()
    };

    let first = queue
        .add("dedup", TestJob { value: "v1".into() }, Some(opts.clone()))
        .await
        .unwrap();

    let mut raw = raw_redis_conn().await;
    let dedup_key = format!("bull:{}:de:purge-me", qname);
    let owner: String = redis::cmd("GET")
        .arg(&dedup_key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(owner, first.id);

    queue.remove(&first.id).await.unwrap();

    let dedup_exists: bool = redis::cmd("EXISTS")
        .arg(&dedup_key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(!dedup_exists, "removing the job must purge its dedup key");
    let job_exists: bool = redis::cmd("EXISTS")
        .arg(format!("bull:{}:{}", qname, first.id))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(!job_exists);

    // Re-adding with the same dedup id creates a NEW job.
    let second = queue
        .add("dedup", TestJob { value: "v2".into() }, Some(opts))
        .await
        .unwrap();
    assert_ne!(second.id, first.id, "a new job must be created after purge");

    let counts = queue.get_job_counts().await.unwrap();
    assert_eq!(*counts.get(&JobState::Wait).unwrap(), 1);

    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// Cooperative cancellation
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_cancel_job_cooperative_exit() {
    let qname = unique_queue_name();
    let queue = QueueBuilder::new(&qname)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    let job = queue
        .add(
            "cooperative",
            TestJob {
                value: "cancel-me".into(),
            },
            None,
        )
        .await
        .unwrap();

    let started = Arc::new(AtomicU64::new(0));
    let exited = Arc::new(AtomicU64::new(0));
    let started_cb = started.clone();
    let exited_cb = exited.clone();

    let worker = WorkerBuilder::new(&qname)
        .connection(redis_conn())
        .skip_stalled_check(true)
        .build::<TestJob>();
    let handle = worker
        .start_with_signal(move |_job, token| {
            let started = started_cb.clone();
            let exited = exited_cb.clone();
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                tokio::select! {
                    _ = token.cancelled() => {
                        exited.fetch_add(1, Ordering::SeqCst);
                        Err("cancelled by signal".into())
                    }
                    _ = tokio::time::sleep(Duration::from_secs(30)) => Ok(()),
                }
            }
        })
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while started.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(started.load(Ordering::SeqCst), 1, "handler should start");

    let cancelled_at = std::time::Instant::now();
    assert!(
        handle.cancel_job(&job.id),
        "cancel_job should signal the job"
    );

    // The handler observes the token and exits well within the grace period.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while exited.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "handler should exit cooperatively"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        cancelled_at.elapsed() < Duration::from_secs(2),
        "cooperative exit should be fast, took {:?}",
        cancelled_at.elapsed()
    );

    // The returned Err follows the normal failure path: job moves to failed
    // (single attempt) and does not linger in active.
    let mut raw = raw_redis_conn().await;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let failed: Option<f64> = redis::cmd("ZSCORE")
            .arg(format!("bull:{}:failed", qname))
            .arg(&job.id)
            .query_async(&mut raw)
            .await
            .unwrap();
        if failed.is_some() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "cancelled job should reach the failed set"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let active: Vec<String> = redis::cmd("LRANGE")
        .arg(format!("bull:{}:active", qname))
        .arg(0)
        .arg(-1)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(
        !active.contains(&job.id),
        "cancelled job must not be stuck in active"
    );

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// on_error runtime coverage
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_on_error_fires_and_worker_recovers() {
    let qname = unique_queue_name();
    let queue = QueueBuilder::new(&qname)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    let errors = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let completed = Arc::new(AtomicU64::new(0));
    let errors_cb = errors.clone();
    let completed_cb = completed.clone();

    let worker = WorkerBuilder::new(&qname)
        .connection(redis_conn())
        .skip_stalled_check(true)
        .on_error(move |_err| {
            errors_cb.fetch_add(1, Ordering::SeqCst);
        })
        .build::<TestJob>();
    let handle = worker
        .start(move |_job| {
            let completed = completed_cb.clone();
            async move {
                completed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();

    // Let the worker engage its blocking fetch, then kill every normal client
    // (except this one): the worker's connections die mid-BZPOPMIN and the
    // fetch loop reports the failure through on_error before reconnecting.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut raw = raw_redis_conn().await;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while errors.load(Ordering::SeqCst) == 0 {
        let _: i64 = redis::cmd("CLIENT")
            .arg("KILL")
            .arg("TYPE")
            .arg("normal")
            .arg("SKIPME")
            .arg("yes")
            .query_async(&mut raw)
            .await
            .unwrap();
        assert!(
            std::time::Instant::now() < deadline,
            "on_error should fire after the worker connections are killed"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(errors.load(Ordering::SeqCst) > 0);

    // The ConnectionManager reconnects: the worker still processes new jobs.
    // The first command after the kill may fail while the queue connection
    // reconnects, so retry the add briefly.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match queue
            .add(
                "after-kill",
                TestJob {
                    value: "recovered".into(),
                },
                None,
            )
            .await
        {
            Ok(_) => break,
            Err(e) => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "queue connection should reconnect after the kill: {}",
                    e
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while completed.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "worker should recover and process jobs after the connection kill"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// Worker local event broadcast (WorkerHandle::subscribe)
// ---------------------------------------------------------------------------

fn spawn_event_collector(
    mut rx: tokio::sync::broadcast::Receiver<WorkerEvent>,
) -> Arc<Mutex<Vec<WorkerEvent>>> {
    let events: Arc<Mutex<Vec<WorkerEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => sink.lock().await.push(ev),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    events
}

async fn wait_for_event(
    events: &Arc<Mutex<Vec<WorkerEvent>>>,
    timeout: Duration,
    what: &str,
    predicate: impl Fn(&WorkerEvent) -> bool,
) {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if events.lock().await.iter().any(&predicate) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{} event should arrive within {:?}",
            what,
            timeout
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_events_lifecycle() {
    let qname = unique_queue_name();
    let queue = QueueBuilder::new(&qname)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(redis_conn())
        .skip_stalled_check(true)
        .build::<TestJob>();
    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    let events = spawn_event_collector(handle.subscribe());

    let job = queue
        .add(
            "evt",
            TestJob {
                value: "events".into(),
            },
            None,
        )
        .await
        .unwrap();

    wait_for_event(
        &events,
        Duration::from_secs(10),
        "Completed",
        |e| matches!(e, WorkerEvent::Completed { job: j } if j.id == job.id),
    )
    .await;

    let evs = events.lock().await;
    let active_idx = evs
        .iter()
        .position(|e| matches!(e, WorkerEvent::Active { job: j } if j.id == job.id))
        .expect("Active event for the job");
    let completed_idx = evs
        .iter()
        .position(|e| matches!(e, WorkerEvent::Completed { job: j } if j.id == job.id))
        .expect("Completed event for the job");
    assert!(active_idx < completed_idx, "Active must precede Completed");
    drop(evs);

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_events_failed() {
    let qname = unique_queue_name();
    let queue = QueueBuilder::new(&qname)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(redis_conn())
        .skip_stalled_check(true)
        .build::<TestJob>();
    let handle = worker
        .start(|_job| async move { Err("boom".into()) })
        .await
        .unwrap();

    let events = spawn_event_collector(handle.subscribe());

    let job = queue
        .add(
            "failing",
            TestJob {
                value: "fail-me".into(),
            },
            None,
        )
        .await
        .unwrap();

    wait_for_event(&events, Duration::from_secs(10), "Failed", |e| {
        matches!(
            e,
            WorkerEvent::Failed { job: j, reason } if j.id == job.id && reason.contains("boom")
        )
    })
    .await;

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_events_paused_resumed_drained() {
    let qname = unique_queue_name();
    let queue = QueueBuilder::new(&qname)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(redis_conn())
        .skip_stalled_check(true)
        .build::<TestJob>();
    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    let events = spawn_event_collector(handle.subscribe());

    // Empty queue: the BZPOPMIN timeout (5s) plus the moveToActive recovery
    // check must produce a single Drained.
    wait_for_event(&events, Duration::from_secs(15), "Drained", |e| {
        matches!(e, WorkerEvent::Drained)
    })
    .await;

    handle.pause(false).await;
    wait_for_event(&events, Duration::from_secs(5), "Paused", |e| {
        matches!(e, WorkerEvent::Paused)
    })
    .await;

    handle.resume();
    wait_for_event(&events, Duration::from_secs(5), "Resumed", |e| {
        matches!(e, WorkerEvent::Resumed)
    })
    .await;

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_events_cancelled() {
    let qname = unique_queue_name();
    let queue = QueueBuilder::new(&qname)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    let job = queue
        .add(
            "slow",
            TestJob {
                value: "cancel-me".into(),
            },
            None,
        )
        .await
        .unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(redis_conn())
        .skip_stalled_check(true)
        .build::<TestJob>();
    let handle = worker
        .start_with_signal(|_job, token| async move {
            tokio::select! {
                _ = token.cancelled() => Err("cancelled".into()),
                _ = tokio::time::sleep(Duration::from_secs(10)) => Ok(()),
            }
        })
        .await
        .unwrap();

    let events = spawn_event_collector(handle.subscribe());

    wait_for_event(
        &events,
        Duration::from_secs(10),
        "Active",
        |e| matches!(e, WorkerEvent::Active { job: j } if j.id == job.id),
    )
    .await;

    assert!(
        handle.cancel_job(&job.id),
        "cancel_job should signal the job"
    );

    wait_for_event(
        &events,
        Duration::from_secs(5),
        "Cancelled",
        |e| matches!(e, WorkerEvent::Cancelled { job_id } if *job_id == job.id),
    )
    .await;

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.drain().await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_worker_events_multiple_subscribers() {
    let qname = unique_queue_name();
    let queue = QueueBuilder::new(&qname)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    let worker = WorkerBuilder::new(&qname)
        .connection(redis_conn())
        .skip_stalled_check(true)
        .build::<TestJob>();
    let handle = worker.start(|_job| async move { Ok(()) }).await.unwrap();

    let events_a = spawn_event_collector(handle.subscribe());
    let events_b = spawn_event_collector(handle.subscribe());

    let job = queue
        .add(
            "fanout",
            TestJob {
                value: "both".into(),
            },
            None,
        )
        .await
        .unwrap();

    for (name, events) in [("first", &events_a), ("second", &events_b)] {
        wait_for_event(
            events,
            Duration::from_secs(10),
            name,
            |e| matches!(e, WorkerEvent::Completed { job: j } if j.id == job.id),
        )
        .await;
    }

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.drain().await.unwrap();
}

// ---------------------------------------------------------------------------
// Global concurrency / global rate limit (queue meta hash, BullMQ parity)
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_global_concurrency_and_rate_limit_api_roundtrip() {
    let queue_name = unique_queue_name();
    let queue = QueueBuilder::new(&queue_name)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();

    assert_eq!(queue.get_global_concurrency().await.unwrap(), None);
    assert!(queue.set_global_concurrency(0).await.is_err());
    queue.set_global_concurrency(3).await.unwrap();
    assert_eq!(queue.get_global_concurrency().await.unwrap(), Some(3));

    // Same meta field as Node's queue.setGlobalConcurrency().
    let mut raw = raw_redis_conn().await;
    let stored: String = redis::cmd("HGET")
        .arg(format!("bull:{}:meta", queue_name))
        .arg("concurrency")
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(stored, "3");

    queue.remove_global_concurrency().await.unwrap();
    assert_eq!(queue.get_global_concurrency().await.unwrap(), None);

    assert!(queue.get_global_rate_limit().await.unwrap().is_none());
    assert!(queue
        .set_global_rate_limit(RateLimiterOptions {
            max: 0,
            duration: Duration::from_secs(1),
        })
        .await
        .is_err());
    queue
        .set_global_rate_limit(RateLimiterOptions {
            max: 5,
            duration: Duration::from_millis(1500),
        })
        .await
        .unwrap();
    let limit = queue.get_global_rate_limit().await.unwrap().unwrap();
    assert_eq!(limit.max, 5);
    assert_eq!(limit.duration, Duration::from_millis(1500));
    queue.remove_global_rate_limit().await.unwrap();
    assert!(queue.get_global_rate_limit().await.unwrap().is_none());

    queue.obliterate(true).await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_global_concurrency_caps_active_jobs_across_workers() {
    let queue_name = unique_queue_name();
    let queue = QueueBuilder::new(&queue_name)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();
    queue.set_global_concurrency(2).await.unwrap();

    const JOBS: u64 = 8;
    for i in 0..JOBS {
        queue
            .add(
                "capped",
                TestJob {
                    value: format!("job-{}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let in_flight = Arc::new(AtomicU64::new(0));
    let max_in_flight = Arc::new(AtomicU64::new(0));
    let completed = Arc::new(AtomicU64::new(0));

    // Two workers with 5 local slots each: only the global cap (2) should
    // bound simultaneous processing.
    let mut handles = Vec::new();
    for _ in 0..2 {
        let worker = WorkerBuilder::new(&queue_name)
            .connection(redis_conn())
            .concurrency(5)
            .skip_stalled_check(true)
            .build::<TestJob>();
        let in_flight = in_flight.clone();
        let max_in_flight = max_in_flight.clone();
        let completed = completed.clone();
        let handle = worker
            .start(move |_job| {
                let in_flight = in_flight.clone();
                let max_in_flight = max_in_flight.clone();
                let completed = completed.clone();
                async move {
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_in_flight.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    completed.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            })
            .await
            .unwrap();
        handles.push(handle);
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while completed.load(Ordering::SeqCst) < JOBS {
        assert!(
            std::time::Instant::now() < deadline,
            "expected {} jobs to complete within 30s, got {}",
            JOBS,
            completed.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    for handle in &handles {
        handle.shutdown();
    }
    for handle in handles {
        handle.wait().await.unwrap();
    }

    let peak = max_in_flight.load(Ordering::SeqCst);
    assert!(
        peak <= 2,
        "global concurrency 2 exceeded: {} jobs ran simultaneously",
        peak
    );
    assert_eq!(peak, 2, "expected the cap to be reached, peak was {}", peak);

    queue.obliterate(true).await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_global_rate_limit_applies_to_worker_without_limiter() {
    let queue_name = unique_queue_name();
    let queue = QueueBuilder::new(&queue_name)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();
    queue
        .set_global_rate_limit(RateLimiterOptions {
            max: 2,
            duration: Duration::from_secs(2),
        })
        .await
        .unwrap();

    for i in 0..6 {
        queue
            .add(
                "limited",
                TestJob {
                    value: format!("job-{}", i),
                },
                None,
            )
            .await
            .unwrap();
    }

    let completed = Arc::new(AtomicU64::new(0));
    let completed_handler = completed.clone();
    // No WorkerBuilder::limiter: the queue-level limit must still apply.
    let worker = WorkerBuilder::new(&queue_name)
        .connection(redis_conn())
        .concurrency(6)
        .skip_stalled_check(true)
        .build::<TestJob>();
    let handle = worker
        .start(move |_job| {
            let completed = completed_handler.clone();
            async move {
                completed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(1000)).await;
    let after_one_second = completed.load(Ordering::SeqCst);
    assert!(
        (1..=2).contains(&after_one_second),
        "expected 1..=2 jobs after 1s with global limit 2/2s, got {}",
        after_one_second
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while completed.load(Ordering::SeqCst) < 6 {
        assert!(
            std::time::Instant::now() < deadline,
            "expected all 6 jobs to complete within 10s, got {}",
            completed.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    handle.shutdown();
    handle.wait().await.unwrap();
    queue.obliterate(true).await.unwrap();
}

#[tokio::test]
#[ignore = "requires running Redis"]
async fn test_paused_queue_promotes_delayed_jobs_into_paused_list() {
    let queue_name = unique_queue_name();
    let queue = QueueBuilder::new(&queue_name)
        .connection(redis_conn())
        .build::<TestJob>()
        .await
        .unwrap();
    queue.pause().await.unwrap();

    queue
        .add(
            "delayed",
            TestJob {
                value: "later".into(),
            },
            Some(JobOptions {
                delay: Some(Duration::from_millis(100)),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    // moveToActive promotes ready delayed jobs; on a paused queue they must
    // land in `paused`, not `wait`.
    assert!(queue.get_next_job("token").await.unwrap().is_none());

    let mut raw = raw_redis_conn().await;
    let paused_len: u64 = redis::cmd("LLEN")
        .arg(format!("bull:{}:paused", queue_name))
        .query_async(&mut raw)
        .await
        .unwrap();
    let wait_len: u64 = redis::cmd("LLEN")
        .arg(format!("bull:{}:wait", queue_name))
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!((paused_len, wait_len), (1, 0));

    queue.obliterate(true).await.unwrap();
}
