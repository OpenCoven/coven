//! Bounded reusable thread pool for daemon HTTP connection handlers.
//!
//! Replaces per-connection `std::thread::Builder::new().spawn` in the Unix,
//! TCP, and Windows accept loops so steady-state polling and API traffic
//! reuses warm OS threads instead of paying thread creation and stack setup on
//! every request. Concurrency limits remain enforced by `slots::Slots` (Unix
//! and Windows) and the active TCP connection map (TCP); the pool caps its own
//! thread count to match and expires idle workers after a bounded TTL.
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub(super) const DEFAULT_MAX_WORKERS: usize = 64;
pub(super) const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

type Job = Box<dyn FnOnce() + Send + 'static>;

struct PoolState {
    queue: VecDeque<Job>,
    /// Total alive or currently-spawning worker threads.
    total_workers: usize,
    /// Workers currently executing a popped job.
    busy_workers: usize,
    /// Workers currently parked in `available.wait_timeout(...)`.
    idle_waiters: usize,
    closed: bool,
}

struct PoolInner {
    name: &'static str,
    max_workers: usize,
    idle_timeout: Duration,
    state: Mutex<PoolState>,
    available: Condvar,
}

pub(super) struct WorkerPool {
    inner: Arc<PoolInner>,
}

impl WorkerPool {
    pub(super) fn new(name: &'static str, max_workers: usize, idle_timeout: Duration) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                name,
                max_workers: max_workers.max(1),
                idle_timeout,
                state: Mutex::new(PoolState {
                    queue: VecDeque::new(),
                    total_workers: 0,
                    busy_workers: 0,
                    idle_waiters: 0,
                    closed: false,
                }),
                available: Condvar::new(),
            }),
        }
    }

    /// Submit one connection handler to the pool.
    ///
    /// Reuses an idle worker when enough unassigned workers already exist to
    /// cover the queued backlog; otherwise spawns a new worker lazily up to
    /// `max_workers`. Comparing `queue.len()` against `total_workers -
    /// busy_workers` ensures a burst of blocking connections never queues
    /// behind a single waking worker. If spawning fails while no workers exist
    /// to drain the queue, the submitted closure is dropped immediately
    /// (releasing any owned slot permit) and the OS error is returned.
    pub(super) fn execute(&self, job: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        let should_spawn = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if state.closed {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "daemon worker pool is closed",
                ));
            }
            state.queue.push_back(Box::new(job));
            if state.idle_waiters > 0 {
                self.inner.available.notify_one();
            }
            let unassigned_workers = state.total_workers.saturating_sub(state.busy_workers);
            if state.queue.len() > unassigned_workers
                && state.total_workers < self.inner.max_workers
            {
                state.total_workers += 1;
                true
            } else {
                false
            }
        };

        if should_spawn {
            let inner = Arc::clone(&self.inner);
            let spawned = std::thread::Builder::new()
                .name(inner.name.into())
                .spawn(move || worker_loop(inner));
            if let Err(error) = spawned {
                let orphaned = {
                    let mut state = self
                        .inner
                        .state
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    state.total_workers = state.total_workers.saturating_sub(1);
                    if state.total_workers == 0 {
                        state.queue.pop_back()
                    } else {
                        None
                    }
                };
                if orphaned.is_some() {
                    drop(orphaned);
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn total_workers(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .total_workers
    }

    #[cfg(test)]
    fn wait_until_idle(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        while (state.busy_workers > 0 || state.idle_waiters == 0) && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let (next, _) = self
                .inner
                .available
                .wait_timeout(state, remaining.min(Duration::from_millis(5)))
                .unwrap_or_else(|poison| poison.into_inner());
            state = next;
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.closed = true;
        drop(state);
        // Wake idle workers so they exit without blocking daemon shutdown on
        // any still-active connection handler.
        self.inner.available.notify_all();
    }
}

fn worker_loop(inner: Arc<PoolInner>) {
    loop {
        let job = {
            let mut state = inner
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let mut idle_since: Option<Instant> = None;
            loop {
                if let Some(job) = state.queue.pop_front() {
                    state.busy_workers += 1;
                    break Some(job);
                }
                if state.closed {
                    state.total_workers = state.total_workers.saturating_sub(1);
                    break None;
                }
                let started = *idle_since.get_or_insert_with(Instant::now);
                let Some(remaining) = inner.idle_timeout.checked_sub(started.elapsed()) else {
                    state.total_workers = state.total_workers.saturating_sub(1);
                    break None;
                };
                if remaining.is_zero() {
                    state.total_workers = state.total_workers.saturating_sub(1);
                    break None;
                }
                state.idle_waiters += 1;
                let (next_state, wait_result) = inner
                    .available
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(|poison| poison.into_inner());
                state = next_state;
                state.idle_waiters = state.idle_waiters.saturating_sub(1);
                if wait_result.timed_out() && state.queue.is_empty() {
                    state.total_workers = state.total_workers.saturating_sub(1);
                    break None;
                }
            }
        };

        let Some(job) = job else {
            return;
        };
        // Isolate panics so a failing handler unwinds its own resources (such
        // as a slot permit) without killing the pooled worker thread.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        let mut state = inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.busy_workers = state.busy_workers.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::mpsc;
    use std::thread::ThreadId;

    #[test]
    fn sequential_jobs_reuse_one_warm_worker_thread() {
        let pool = WorkerPool::new("test-pool-reuse", 8, Duration::from_secs(5));
        let mut seen = HashSet::<ThreadId>::new();
        for _ in 0..16 {
            let (tx, rx) = mpsc::channel();
            pool.execute(move || {
                let _ = tx.send(std::thread::current().id());
            })
            .expect("submit job");
            seen.insert(rx.recv_timeout(Duration::from_secs(5)).expect("job ran"));
            // Wait for the worker to finish returning to the idle pool before
            // submitting the next sequential job so reuse is deterministic.
            pool.wait_until_idle(Duration::from_secs(5));
        }
        assert_eq!(seen.len(), 1, "sequential jobs should reuse one worker");
        assert_eq!(pool.total_workers(), 1);
    }

    #[test]
    fn burst_of_blocking_jobs_with_one_idle_worker_spawns_all_needed_workers() {
        let pool = WorkerPool::new("test-pool-burst", 8, Duration::from_secs(5));
        // Warm up one idle worker first (mirrors initial health check before a
        // sudden burst of concurrent blocking connections).
        let (warm_tx, warm_rx) = mpsc::channel();
        pool.execute(move || {
            let _ = warm_tx.send(());
        })
        .expect("warmup");
        warm_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("warmed");
        pool.wait_until_idle(Duration::from_secs(5));

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release = Arc::new(Mutex::new(release_rx));
        for i in 0..8 {
            let started_tx = started_tx.clone();
            let release = Arc::clone(&release);
            pool.execute(move || {
                let _ = started_tx.send(i);
                let _ = release.lock().unwrap().recv_timeout(Duration::from_secs(5));
            })
            .expect("submit burst job");
        }
        // All 8 blocking jobs must start concurrently without stalling behind
        // the single pre-warmed worker.
        for _ in 0..8 {
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("every burst job must start immediately");
        }
        assert_eq!(pool.total_workers(), 8);
        for _ in 0..8 {
            let _ = release_tx.send(());
        }
    }

    #[test]
    fn concurrency_never_exceeds_max_workers_and_drains_queue() {
        let pool = WorkerPool::new("test-pool-cap", 2, Duration::from_secs(5));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release = Arc::new(Mutex::new(release_rx));
        let (done_tx, done_rx) = mpsc::channel();

        for i in 0..4 {
            let started_tx = started_tx.clone();
            let release = Arc::clone(&release);
            let done_tx = done_tx.clone();
            pool.execute(move || {
                let _ = started_tx.send(i);
                if i < 2 {
                    let _ = release.lock().unwrap().recv_timeout(Duration::from_secs(5));
                }
                let _ = done_tx.send(i);
            })
            .expect("submit job");
        }

        // First two occupy the two capped workers.
        let _ = started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("job 1 started");
        let _ = started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("job 2 started");
        assert_eq!(pool.total_workers(), 2);

        release_tx.send(()).expect("release 1");
        release_tx.send(()).expect("release 2");

        let mut completed = Vec::new();
        for _ in 0..4 {
            completed.push(done_rx.recv_timeout(Duration::from_secs(5)).expect("done"));
        }
        completed.sort_unstable();
        assert_eq!(completed, vec![0, 1, 2, 3]);
        assert!(pool.total_workers() <= 2);
    }

    #[test]
    fn panicking_job_keeps_worker_alive_and_drops_owned_resources() {
        let pool = WorkerPool::new("test-pool-panic", 1, Duration::from_secs(5));
        let (dropped_tx, dropped_rx) = mpsc::channel();
        struct DropSignal(mpsc::Sender<()>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let signal = DropSignal(dropped_tx);
        pool.execute(move || {
            let _guard = signal;
            panic!("intentional worker test panic");
        })
        .expect("submit panicking job");
        dropped_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("owned guard dropped on unwind");

        let (ok_tx, ok_rx) = mpsc::channel();
        pool.execute(move || {
            let _ = ok_tx.send(42_u8);
        })
        .expect("submit recovery job");
        assert_eq!(
            ok_rx.recv_timeout(Duration::from_secs(5)).expect("ran"),
            42_u8
        );
        assert_eq!(pool.total_workers(), 1);
    }

    #[test]
    fn idle_worker_exits_after_idle_timeout() {
        let pool = WorkerPool::new("test-pool-idle", 2, Duration::from_millis(20));
        let (tx, rx) = mpsc::channel();
        pool.execute(move || {
            let _ = tx.send(());
        })
        .expect("submit job");
        rx.recv_timeout(Duration::from_secs(5)).expect("job ran");

        let deadline = Instant::now() + Duration::from_secs(5);
        while pool.total_workers() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pool.total_workers(), 0);
    }
}
