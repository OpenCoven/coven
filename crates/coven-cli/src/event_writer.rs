//! Bounded, daemon-owned persistence for high-volume live-session events.
//!
//! PTY drains must never open a SQLite connection for every raw read.  This
//! module owns an event writer and an ordered settlement worker, accepts a
//! byte-bounded stream of events, and commits short batches. Terminal events reserve space
//! and wait for a commit acknowledgement, so an accepted output chunk cannot
//! be overtaken by a following exit event.

use crate::timestamp::UtcTime;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{mpsc, Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use anyhow::{anyhow, Context, Result};
use rusqlite::{Connection, ErrorCode, TransactionBehavior};
use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

use crate::automations::contract::types::TerminalOutcome;
use crate::{pty_runner::PtyRunResult, store, STORE_FILE_NAME};

const DEFAULT_CAPACITY_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const RESERVED_CRITICAL_BYTES: usize = 128 * 1024;
const EVENT_OVERHEAD_BYTES: usize = 512;
const MAX_BATCH_EVENTS: usize = 64;
const COALESCE_WINDOW: Duration = Duration::from_millis(12);
/// Output held per session while its input boundary is reserved (#1396).
const MAX_DEFERRED_BYTES: usize = 64 * 1024;
const SQLITE_LOCK_COMMIT_ATTEMPTS: usize = 4;
const SQLITE_LOCK_RETRY_DELAY: Duration = Duration::from_millis(50);
const MAX_PENDING_SETTLEMENTS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventWriterHealth {
    /// `healthy`, `pressured`, or `failed`.  Pressure remains visible for the
    /// daemon lifetime so a rejected raw chunk is never silently forgotten.
    pub state: String,
    #[serde(default)]
    pub queued_events: usize,
    pub queued_bytes: usize,
    pub capacity_bytes: usize,
    pub dropped_output_events: u64,
    pub dropped_output_bytes: u64,
    pub connection_opens: u64,
    pub transactions: u64,
    pub committed_events: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Clone)]
pub struct EventWriter {
    shared: Arc<Shared>,
    _lifecycle: Arc<WriterLifecycle>,
}

struct WriterLifecycle {
    shared: Arc<Shared>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Drop for WriterLifecycle {
    fn drop(&mut self) {
        let mut queue = lock_queue(&self.shared);
        queue.shutdown = true;
        self.shared.available.notify_all();
        drop(queue);
        if let Some(worker) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = worker.join();
        }
    }
}

struct Shared {
    queue: Mutex<Queue>,
    available: Condvar,
    capacity_bytes: usize,
    output_capacity_bytes: usize,
    health: Mutex<EventWriterHealth>,
    settlements: Arc<SettlementCapacity>,
    turns: store::registration::WriteTurns,
}

struct SettlementCapacity {
    pending: Mutex<usize>,
    available: Condvar,
}

struct SettlementPermit(Arc<SettlementCapacity>);

fn settlement_capacity() -> Arc<SettlementCapacity> {
    Arc::new(SettlementCapacity {
        pending: Mutex::new(0),
        available: Condvar::new(),
    })
}

impl Drop for SettlementPermit {
    fn drop(&mut self) {
        let mut pending = self.0.pending.lock().unwrap_or_else(|e| e.into_inner());
        *pending -= 1;
        self.0.available.notify_one();
    }
}

struct Queue {
    items: VecDeque<QueuedEvent>,
    queued_events: usize,
    queued_bytes: usize,
    failed: Option<String>,
    shutdown: bool,
    truncations: HashMap<String, OutputTruncation>,
    closing_sessions: HashSet<String>,
    deferred: HashMap<String, Deferral>,
}

/// Output that arrived while a session's input boundary was reserved. A
/// stream harness answers its stdin within milliseconds, often before the
/// input commits, so that output is held in arrival order and admitted right
/// behind the input when the reservation settles (#1396). It is bounded per
/// session and held outside queue capacity, so it can never stall the commit
/// it waits on.
#[derive(Default)]
struct Deferral {
    items: Vec<QueuedEvent>,
    bytes: usize,
    /// Set by the first chunk that cannot be held. Later chunks drop into the
    /// same episode, so held output never runs ahead of its marker.
    dropping: bool,
}

struct OutputTruncation {
    dropped_events: u64,
    dropped_bytes: u64,
    created_at: String,
}

struct QueuedEvent {
    event: PendingEvent,
    bytes: usize,
    completion: Option<mpsc::SyncSender<std::result::Result<(), String>>>,
}

pub(crate) struct EventBoundaryReservation {
    writer: EventWriter,
    session_id: String,
    event: Option<PendingEvent>,
    bytes: usize,
    detached: Option<OutputTruncation>,
    active: bool,
}

impl EventBoundaryReservation {
    pub(crate) fn commit(mut self) -> Result<()> {
        let event = self.event.take().expect("reservation event is present");
        let marker = self
            .detached
            .take()
            .map(|truncation| truncation_marker(&self.session_id, truncation));
        let result = self
            .writer
            .enqueue_closed_critical(event, self.bytes, marker);
        let mut queue = self.writer.lock_queue();
        queue.closing_sessions.remove(&self.session_id);
        self.writer
            .settle_deferred(&mut queue, &self.session_id, None);
        self.writer.shared.available.notify_all();
        drop(queue);
        self.active = false;
        result
    }

    /// Restore the detached episode when the reserved action is rejected.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn cancel(mut self) {
        self.restore();
    }

    fn restore(&mut self) {
        if !self.active {
            return;
        }
        let mut queue = self.writer.lock_queue();
        queue.closing_sessions.remove(&self.session_id);
        let detached = self.detached.take();
        self.writer
            .settle_deferred(&mut queue, &self.session_id, detached);
        self.writer.shared.available.notify_all();
        self.event.take();
        drop(queue);
        self.active = false;
    }
}

impl Drop for EventBoundaryReservation {
    fn drop(&mut self) {
        self.restore();
    }
}

enum PendingEvent {
    Output {
        session_id: String,
        data: String,
        created_at: String,
    },
    Record {
        record: store::EventRecord,
        request_adoption_id: Option<String>,
    },
    Exit {
        session_id: String,
        result: PtyRunResult,
        _settlement_permit: SettlementPermit,
        settlement_completion: mpsc::SyncSender<()>,
        /// Why the session failed, when the launcher knows (#1268). Bounded
        /// by the launcher; absent from the payload when `None`.
        error: Option<String>,
        created_at: String,
    },
}

impl PendingEvent {
    fn session_id(&self) -> &str {
        match self {
            Self::Output { session_id, .. } | Self::Exit { session_id, .. } => session_id,
            Self::Record { record, .. } => &record.session_id,
        }
    }
}

impl EventWriter {
    pub(crate) fn write_turns(&self) -> store::registration::WriteTurns {
        self.shared.turns.clone()
    }

    pub fn start(coven_home: PathBuf) -> Result<Self> {
        Self::start_with_capacity(coven_home, DEFAULT_CAPACITY_BYTES)
    }

    pub(crate) fn start_with_capacity(coven_home: PathBuf, capacity_bytes: usize) -> Result<Self> {
        Self::start_with_capacity_and_setup(coven_home, capacity_bytes, |_| Ok(()))
    }

    fn start_with_capacity_and_setup(
        coven_home: PathBuf,
        capacity_bytes: usize,
        setup: impl FnOnce(&mut Connection) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        Self::start_with_workers(coven_home, capacity_bytes, setup, |home, conn, session| {
            crate::coven_calls::settle_session_or_warn(home, conn, session, None);
        })
    }

    fn start_with_workers(
        coven_home: PathBuf,
        capacity_bytes: usize,
        setup: impl FnOnce(&mut Connection) -> Result<()> + Send + 'static,
        settle: impl FnMut(&std::path::Path, &Connection, &str) + Send + 'static,
    ) -> Result<Self> {
        anyhow::ensure!(
            capacity_bytes > RESERVED_CRITICAL_BYTES,
            "event writer capacity must reserve room for critical events"
        );
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                items: VecDeque::new(),
                queued_events: 0,
                queued_bytes: 0,
                failed: None,
                shutdown: false,
                truncations: HashMap::new(),
                closing_sessions: HashSet::new(),
                deferred: HashMap::new(),
            }),
            available: Condvar::new(),
            capacity_bytes,
            output_capacity_bytes: capacity_bytes - RESERVED_CRITICAL_BYTES,
            health: Mutex::new(EventWriterHealth {
                state: "healthy".to_string(),
                queued_events: 0,
                queued_bytes: 0,
                capacity_bytes,
                dropped_output_events: 0,
                dropped_output_bytes: 0,
                connection_opens: 0,
                transactions: 0,
                committed_events: 0,
                last_error: None,
            }),
            settlements: settlement_capacity(),
            turns: Default::default(),
        });
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("coven-event-writer".to_string())
            .spawn(move || run_worker(worker_shared, coven_home, ready_tx, setup, settle))
            .context("failed to spawn Coven event writer")?;
        let lifecycle = Arc::new(WriterLifecycle {
            shared: Arc::clone(&shared),
            worker: Mutex::new(Some(worker)),
        });
        match ready_rx
            .recv()
            .context("event writer stopped before opening its store connection")?
        {
            Ok(()) => Ok(Self {
                shared,
                _lifecycle: lifecycle,
            }),
            Err(message) => Err(anyhow!(message)),
        }
    }

    /// Queue raw PTY output without blocking the drain thread.  Raw output is
    /// the only lossy class under pressure; the health response carries the
    /// exact rejected count and byte total.
    pub fn record_output(&self, session_id: &str, data: String) -> Result<bool> {
        if data.is_empty() {
            return Ok(true);
        }
        let bytes = data.len().saturating_add(EVENT_OVERHEAD_BYTES);
        let event = PendingEvent::Output {
            session_id: session_id.to_string(),
            data,
            created_at: crate::api::current_timestamp(),
        };
        self.enqueue_output(event, bytes)
    }

    /// Check whether a critical record with this payload can fit in this
    /// writer. This lets request handlers reject known-oversized input before
    /// its transport side effect occurs.
    pub(crate) fn can_record_critical_payload(&self, payload: &serde_json::Value) -> Result<bool> {
        let payload_json =
            serde_json::to_string(payload).context("failed to serialize event writer payload")?;
        Ok(payload_json.len().saturating_add(EVENT_OVERHEAD_BYTES) <= self.shared.capacity_bytes)
    }

    /// Persist a non-output event on the critical path for accepted direct
    /// live-session input, kill, and cast events. Pending truncation markers
    /// commit before the boundary event, and the caller waits for the writer's
    /// commit acknowledgement instead of silently dropping the event.
    pub fn record(&self, session_id: &str, kind: &str, payload: serde_json::Value) -> Result<()> {
        self.reserve_record(session_id, kind, payload, None)?
            .commit()
    }

    pub(crate) fn reserve_record(
        &self,
        session_id: &str,
        kind: &str,
        payload: serde_json::Value,
        request_adoption_id: Option<&str>,
    ) -> Result<EventBoundaryReservation> {
        let record = store::EventRecord {
            seq: 0,
            id: Uuid::new_v4().to_string(),
            session_id: session_id.to_string(),
            kind: kind.to_string(),
            payload_json: serde_json::to_string(&payload)
                .context("failed to serialize event writer payload")?,
            created_at: crate::api::current_timestamp(),
        };
        let bytes = record
            .payload_json
            .len()
            .saturating_add(EVENT_OVERHEAD_BYTES);
        anyhow::ensure!(
            bytes <= self.shared.capacity_bytes,
            "critical event exceeds event writer capacity"
        );
        let event = PendingEvent::Record {
            record,
            request_adoption_id: request_adoption_id.map(ToOwned::to_owned),
        };
        let mut queue = self.lock_queue();
        loop {
            if let Some(error) = &queue.failed {
                return Err(anyhow!(error.clone()));
            }
            if queue.closing_sessions.insert(session_id.to_string()) {
                let detached = queue.truncations.remove(session_id);
                queue
                    .deferred
                    .insert(session_id.to_string(), Deferral::default());
                return Ok(EventBoundaryReservation {
                    writer: self.clone(),
                    session_id: session_id.to_string(),
                    event: Some(event),
                    bytes,
                    detached,
                    active: true,
                });
            }
            queue = self
                .shared
                .available
                .wait(queue)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Insert the terminal event only after every prior accepted event has
    /// committed.  The caller receives database failures synchronously.
    pub fn record_exit(&self, session_id: &str, result: PtyRunResult) -> Result<()> {
        self.record_exit_with_error(session_id, result, None)
    }

    /// `record_exit` with the failure text a client should see after the
    /// fact, so a `failed` session's ledger explains itself (#1268).
    pub fn record_exit_with_error(
        &self,
        session_id: &str,
        result: PtyRunResult,
        error: Option<String>,
    ) -> Result<()> {
        let capacity = &self.shared.settlements;
        let mut pending = capacity.pending.lock().unwrap_or_else(|e| e.into_inner());
        while *pending >= MAX_PENDING_SETTLEMENTS {
            pending = capacity
                .available
                .wait(pending)
                .unwrap_or_else(|e| e.into_inner());
        }
        *pending += 1;
        drop(pending);
        let (settlement_completion, settlement_done) = mpsc::sync_channel(1);
        let bytes = EVENT_OVERHEAD_BYTES.saturating_add(error.as_ref().map_or(0, String::len));
        self.enqueue_critical(
            PendingEvent::Exit {
                session_id: session_id.to_string(),
                result,
                _settlement_permit: SettlementPermit(Arc::clone(capacity)),
                settlement_completion,
                error,
                created_at: crate::api::current_timestamp(),
            },
            bytes,
        )?;
        // Settlement is best effort, but preserve the exit caller's existing
        // guarantee that the attempt has finished before it resumes. The
        // session boundary was already released after the event commit.
        let _ = settlement_done.recv();
        Ok(())
    }

    pub fn health(&self) -> EventWriterHealth {
        self.shared
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn enqueue_output(&self, event: PendingEvent, bytes: usize) -> Result<bool> {
        let mut queue = self.lock_queue();
        if let Some(error) = &queue.failed {
            return Err(anyhow!(error.clone()));
        }
        let queued_bytes = queue.queued_bytes;
        let output_capacity = self.shared.output_capacity_bytes;
        if let Some(deferral) = queue.deferred.get_mut(event.session_id()) {
            // Hold only what would be admitted if released now, so `true`
            // still means accepted. A queue that fills before the release
            // drops the chunk there, into the health counters and a marker.
            let held = deferral.bytes.saturating_add(bytes);
            if !deferral.dropping
                && held <= MAX_DEFERRED_BYTES
                && queued_bytes.saturating_add(held) <= output_capacity
            {
                deferral.bytes += bytes;
                deferral.items.push(QueuedEvent {
                    event,
                    bytes,
                    completion: None,
                });
                return Ok(true);
            }
            deferral.dropping = true;
        }
        self.admit_output(&mut queue, event, bytes)
    }

    /// Queues one output chunk behind any pending truncation marker, or drops
    /// it into the session's episode when the session is closing or the
    /// queue is full.
    fn admit_output(&self, queue: &mut Queue, event: PendingEvent, bytes: usize) -> Result<bool> {
        let (session_id, dropped_bytes, created_at) = match &event {
            PendingEvent::Output {
                session_id,
                data,
                created_at,
            } => (session_id, data.len(), created_at),
            _ => unreachable!("admit_output only accepts output events"),
        };
        if queue.closing_sessions.contains(session_id)
            || bytes > self.shared.output_capacity_bytes
            || queue.queued_bytes.saturating_add(bytes) > self.shared.output_capacity_bytes
        {
            record_output_drop(queue, session_id, dropped_bytes, created_at);
            let mut health = self.lock_health();
            health.state = "pressured".to_string();
            health.dropped_output_events = health.dropped_output_events.saturating_add(1);
            health.dropped_output_bytes = health
                .dropped_output_bytes
                .saturating_add(dropped_bytes as u64);
            return Ok(false);
        }
        let marker = take_truncation_marker(queue, session_id);
        let marker_bytes = marker.as_ref().map_or(0, |item| item.bytes);
        anyhow::ensure!(
            queue
                .queued_bytes
                .saturating_add(marker_bytes)
                .saturating_add(bytes)
                <= self.shared.capacity_bytes,
            "accepted output exceeded event writer capacity"
        );
        if let Some(marker) = marker {
            queue.queued_events += 1;
            queue.queued_bytes += marker.bytes;
            queue.items.push_back(marker);
        }
        queue.queued_events += 1;
        queue.queued_bytes += bytes;
        self.update_queue_health(queue.queued_events, queue.queued_bytes);
        queue.items.push_back(QueuedEvent {
            event,
            bytes,
            completion: None,
        });
        self.shared.available.notify_one();
        Ok(true)
    }

    /// Admits the output a reservation held, once its session boundary is
    /// released. `before` is a cancelled reservation's detached episode: it
    /// is marked ahead of the held output, and drops seen during the
    /// reservation, which all came after the held output, stay pending behind
    /// it. With nothing held, `before` merges into that pending episode, so a
    /// rejected input leaves one contiguous episode as it always did.
    fn settle_deferred(
        &self,
        queue: &mut Queue,
        session_id: &str,
        before: Option<OutputTruncation>,
    ) {
        let held = queue
            .deferred
            .remove(session_id)
            .map(|deferral| deferral.items)
            .unwrap_or_default();
        if held.is_empty() {
            if let Some(before) = before {
                restore_truncation(queue, session_id, before);
            }
            return;
        }
        let during = queue.truncations.remove(session_id);
        if let Some(before) = before {
            queue.truncations.insert(session_id.to_string(), before);
        }
        for item in held {
            // A failed writer fails every producer; the held chunk goes with it.
            if queue.failed.is_some() || self.admit_output(queue, item.event, item.bytes).is_err() {
                break;
            }
        }
        if let Some(during) = during {
            merge_later_truncation(queue, session_id, during);
        }
    }

    fn enqueue_critical(&self, event: PendingEvent, bytes: usize) -> Result<()> {
        anyhow::ensure!(
            bytes <= self.shared.capacity_bytes,
            "critical event exceeds event writer capacity"
        );
        let session_id = event.session_id().to_string();
        let marker = {
            let mut queue = self.lock_queue();
            loop {
                if let Some(error) = &queue.failed {
                    return Err(anyhow!(error.clone()));
                }
                if queue.closing_sessions.insert(session_id.clone()) {
                    break take_truncation_marker(&mut queue, &session_id);
                }
                queue = self
                    .shared
                    .available
                    .wait(queue)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };

        let result = self.enqueue_closed_critical(event, bytes, marker);
        self.release_boundary(&session_id);
        result
    }

    fn release_boundary(&self, session_id: &str) {
        let mut queue = self.lock_queue();
        queue.closing_sessions.remove(session_id);
        self.shared.available.notify_all();
    }

    fn enqueue_closed_critical(
        &self,
        event: PendingEvent,
        bytes: usize,
        marker: Option<QueuedEvent>,
    ) -> Result<()> {
        let (completion_tx, completion_rx) = mpsc::sync_channel(1);
        let mut queue = self.lock_queue();
        if let Some(error) = &queue.failed {
            return Err(anyhow!(error.clone()));
        }
        let marker_bytes = marker.as_ref().map_or(0, |item| item.bytes);
        if marker_bytes.saturating_add(bytes) <= self.shared.capacity_bytes {
            loop {
                if let Some(error) = &queue.failed {
                    return Err(anyhow!(error.clone()));
                }
                if queue
                    .queued_bytes
                    .saturating_add(marker_bytes)
                    .saturating_add(bytes)
                    <= self.shared.capacity_bytes
                {
                    break;
                }
                queue = self
                    .shared
                    .available
                    .wait(queue)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }

            if let Some(marker) = marker {
                queue.queued_events += 1;
                queue.queued_bytes += marker.bytes;
                queue.items.push_back(marker);
            }
            queue.queued_events += 1;
            queue.queued_bytes += bytes;
            self.update_queue_health(queue.queued_events, queue.queued_bytes);
            queue.items.push_back(QueuedEvent {
                event,
                bytes,
                completion: Some(completion_tx),
            });
            self.shared.available.notify_one();
            drop(queue);
            receive_completion(
                completion_rx,
                "event writer stopped before committing a critical event",
            )
        } else {
            let mut marker =
                marker.expect("marker is required when combined capacity is impossible");
            let (marker_tx, marker_rx) = mpsc::sync_channel(1);
            loop {
                if let Some(error) = &queue.failed {
                    return Err(anyhow!(error.clone()));
                }
                if queue.queued_bytes.saturating_add(marker.bytes) <= self.shared.capacity_bytes {
                    break;
                }
                queue = self
                    .shared
                    .available
                    .wait(queue)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            marker.completion = Some(marker_tx);
            queue.queued_events += 1;
            queue.queued_bytes += marker.bytes;
            queue.items.push_back(marker);
            self.update_queue_health(queue.queued_events, queue.queued_bytes);
            self.shared.available.notify_one();
            drop(queue);
            receive_completion(
                marker_rx,
                "event writer stopped before committing truncation marker",
            )?;
            self.enqueue_closed_critical_event(event, bytes)
        }
    }

    fn enqueue_closed_critical_event(&self, event: PendingEvent, bytes: usize) -> Result<()> {
        let (completion_tx, completion_rx) = mpsc::sync_channel(1);
        let mut queue = self.lock_queue();
        loop {
            if let Some(error) = &queue.failed {
                return Err(anyhow!(error.clone()));
            }
            if queue.queued_bytes.saturating_add(bytes) <= self.shared.capacity_bytes {
                break;
            }
            queue = self
                .shared
                .available
                .wait(queue)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        queue.queued_events += 1;
        queue.queued_bytes += bytes;
        self.update_queue_health(queue.queued_events, queue.queued_bytes);
        queue.items.push_back(QueuedEvent {
            event,
            bytes,
            completion: Some(completion_tx),
        });
        self.shared.available.notify_one();
        drop(queue);
        receive_completion(
            completion_rx,
            "event writer stopped before committing a critical event",
        )
    }

    fn lock_queue(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.shared
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_health(&self) -> std::sync::MutexGuard<'_, EventWriterHealth> {
        self.shared
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn update_queue_health(&self, events: usize, bytes: usize) {
        let mut health = self.lock_health();
        health.queued_events = events;
        health.queued_bytes = bytes;
    }
}

fn run_worker(
    shared: Arc<Shared>,
    coven_home: PathBuf,
    ready: mpsc::SyncSender<std::result::Result<(), String>>,
    setup: impl FnOnce(&mut Connection) -> Result<()>,
    settle: impl FnMut(&std::path::Path, &Connection, &str) + Send + 'static,
) {
    let path = coven_home.join(STORE_FILE_NAME);
    let mut conn = match store::open_initialized_store(&path) {
        Ok(conn) => conn,
        Err(error) => {
            let message = format!("failed to open daemon event writer: {error:#}");
            let _ = fail_writer(&shared, message.clone());
            let _ = ready.send(Err(message));
            return;
        }
    };
    if let Err(error) = setup(&mut conn) {
        let message = format!("failed to configure daemon event writer: {error:#}");
        let _ = fail_writer(&shared, message.clone());
        let _ = ready.send(Err(message));
        return;
    }
    let settlement_conn = match store::open_initialized_store(&path) {
        Ok(conn) => conn,
        Err(error) => {
            let message = format!("failed to open settlement worker: {error:#}");
            let _ = fail_writer(&shared, message.clone());
            let _ = ready.send(Err(message));
            return;
        }
    };
    let (settlement_tx, settlement_rx) = mpsc::channel::<QueuedEvent>();
    let settlement_home = coven_home.clone();
    let settlement_worker = match thread::Builder::new()
        .name("coven-call-settlement".to_string())
        .spawn(move || {
            let mut settle = settle;
            for item in settlement_rx {
                if let PendingEvent::Exit {
                    session_id,
                    settlement_completion,
                    ..
                } = &item.event
                {
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        settle(&settlement_home, &settlement_conn, session_id);
                    }))
                    .is_err()
                    {
                        use std::io::Write;
                        let _ = writeln!(std::io::stderr(), "[coven-calls] warn: settlement worker panicked for session {session_id}");
                    }
                    let _ = settlement_completion.send(());
                }
            }
        }) {
        Ok(worker) => worker,
        Err(error) => {
            let message = format!("failed to spawn settlement worker: {error}");
            let _ = fail_writer(&shared, message.clone());
            let _ = ready.send(Err(message));
            return;
        }
    };
    let mut health = lock_health(&shared);
    health.connection_opens = 1;
    drop(health);
    let _ = ready.send(Ok(()));

    loop {
        let Some(batch) = take_batch(&shared) else {
            break;
        };
        let result = retry_transient_sqlite_lock(
            || commit_batch(&mut conn, &coven_home, &batch, &shared.turns),
            SQLITE_LOCK_COMMIT_ATTEMPTS,
            SQLITE_LOCK_RETRY_DELAY,
        );
        match result {
            Ok(committed) => {
                let mut health = lock_health(&shared);
                health.transactions += 1;
                health.committed_events += committed as u64;
                drop(health);
                // Settlement has its own admission limit; it cannot consume
                // event capacity or delay an event acknowledgement.
                for item in batch {
                    release_capacity(&shared, 1, item.bytes);
                    complete(std::slice::from_ref(&item), Ok(()));
                    if matches!(item.event, PendingEvent::Exit { .. }) {
                        if let Err(error) = settlement_tx.send(item) {
                            use std::io::Write;
                            let _ = writeln!(
                                std::io::stderr(),
                                "[coven-calls] warn: settlement worker stopped"
                            );
                            drop(error);
                        }
                    }
                }
            }
            Err(error) => {
                let classification = if is_sqlite_full(&error) {
                    " [SQLITE_FULL]"
                } else {
                    ""
                };
                let message = format!("event writer commit failed{classification}: {error:#}");
                // Latch failure before releasing capacity. Otherwise a producer
                // can enqueue a critical event in the release/failure window and
                // wait forever after this worker exits.
                let pending = fail_writer(&shared, message.clone());
                complete(&batch, Err(message));
                complete(
                    &pending,
                    Err("event writer stopped after a commit failure".to_string()),
                );
                break;
            }
        }
    }
    drop(settlement_tx);
    let _ = settlement_worker.join();
}

fn retry_transient_sqlite_lock<T>(
    mut operation: impl FnMut() -> Result<T>,
    attempts: usize,
    retry_delay: Duration,
) -> Result<T> {
    assert!(attempts > 0, "SQLite retry attempts must be non-zero");
    for attempt in 0..attempts {
        match operation() {
            Ok(value) => return Ok(value),
            Err(error) if is_transient_sqlite_lock(&error) && attempt + 1 < attempts => {
                thread::sleep(retry_delay);
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("SQLite retry loop either succeeds or returns its final error")
}

fn is_transient_sqlite_lock(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
            .is_some_and(|code| matches!(code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked))
    })
}

fn is_sqlite_full(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
            == Some(ErrorCode::DiskFull)
    })
}

fn take_batch(shared: &Arc<Shared>) -> Option<Vec<QueuedEvent>> {
    let mut queue = lock_queue(shared);
    while queue.items.is_empty() && !queue.shutdown {
        queue = shared
            .available
            .wait(queue)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    if queue.items.is_empty() {
        return None;
    }
    let mut batch = vec![queue.items.pop_front().expect("queue was checked")];
    let deadline = Instant::now() + COALESCE_WINDOW;
    while batch.len() < MAX_BATCH_EVENTS {
        if let Some(item) = queue.items.pop_front() {
            batch.push(item);
            continue;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let (next, timeout) = shared
            .available
            .wait_timeout(queue, remaining)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue = next;
        if timeout.timed_out() {
            break;
        }
    }
    Some(batch)
}

struct CoalescedOutput<'a> {
    session_id: &'a str,
    data: String,
    created_at: &'a str,
}

fn commit_batch(
    conn: &mut Connection,
    coven_home: &std::path::Path,
    batch: &[QueuedEvent],
    turns: &store::registration::WriteTurns,
) -> Result<usize> {
    let privacy = crate::privacy::load_compiled_config(coven_home)
        .unwrap_or_else(|_| crate::privacy::CompiledPrivacyConfig::default_shared());
    let _turn = turns.for_connection(conn)?;
    let transaction = begin_event_writer_transaction(conn)?;
    let mut committed = 0;
    let mut output: Option<CoalescedOutput<'_>> = None;
    for item in batch {
        match &item.event {
            PendingEvent::Output {
                session_id,
                data,
                created_at,
            } => {
                if let Some(pending) = output
                    .as_mut()
                    .filter(|pending| pending.session_id == session_id.as_str())
                {
                    pending.data.push_str(data);
                } else {
                    flush_output(
                        &transaction,
                        coven_home,
                        &privacy,
                        &mut output,
                        &mut committed,
                    )?;
                    output = Some(CoalescedOutput {
                        session_id: session_id.as_str(),
                        data: data.clone(),
                        created_at: created_at.as_str(),
                    });
                }
            }
            PendingEvent::Record {
                record,
                request_adoption_id,
            } => {
                flush_output(
                    &transaction,
                    coven_home,
                    &privacy,
                    &mut output,
                    &mut committed,
                )?;
                store::insert_event_with_compiled_privacy(
                    &transaction,
                    coven_home,
                    record,
                    &privacy,
                    request_adoption_id.as_deref(),
                )?;
                committed += 1;
            }
            PendingEvent::Exit {
                session_id,
                result,
                error,
                created_at,
                ..
            } => {
                flush_output(
                    &transaction,
                    coven_home,
                    &privacy,
                    &mut output,
                    &mut committed,
                )?;
                record_exit_with_privacy(
                    &transaction,
                    coven_home,
                    &privacy,
                    session_id,
                    result,
                    error.as_deref(),
                    created_at,
                )?;
                committed += 1;
            }
        }
    }
    flush_output(
        &transaction,
        coven_home,
        &privacy,
        &mut output,
        &mut committed,
    )?;
    transaction
        .commit()
        .context("failed to commit event writer transaction")?;
    Ok(committed)
}

fn begin_event_writer_transaction(conn: &mut Connection) -> Result<rusqlite::Transaction<'_>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .context("failed to begin event writer transaction")
}

fn record_output_drop(queue: &mut Queue, session_id: &str, dropped_bytes: usize, created_at: &str) {
    let truncation = queue
        .truncations
        .entry(session_id.to_string())
        .or_insert_with(|| OutputTruncation {
            dropped_events: 0,
            dropped_bytes: 0,
            created_at: created_at.to_string(),
        });
    truncation.dropped_events = truncation.dropped_events.saturating_add(1);
    truncation.dropped_bytes = truncation
        .dropped_bytes
        .saturating_add(dropped_bytes as u64);
}

fn truncation_marker(session_id: &str, truncation: OutputTruncation) -> QueuedEvent {
    let payload_json = serde_json::to_string(&json!({
        "droppedEvents": truncation.dropped_events,
        "droppedBytes": truncation.dropped_bytes,
    }))
    .expect("truncation marker payload is always serializable");
    let bytes = payload_json.len().saturating_add(EVENT_OVERHEAD_BYTES);
    QueuedEvent {
        event: PendingEvent::Record {
            record: store::EventRecord {
                seq: 0,
                id: Uuid::new_v4().to_string(),
                session_id: session_id.to_string(),
                kind: "output_truncated".to_string(),
                payload_json,
                created_at: truncation.created_at,
            },
            request_adoption_id: None,
        },
        bytes,
        completion: None,
    }
}

fn take_truncation_marker(queue: &mut Queue, session_id: &str) -> Option<QueuedEvent> {
    queue
        .truncations
        .remove(session_id)
        .map(|truncation| truncation_marker(session_id, truncation))
}

/// Adds an episode that began after the session's pending one, keeping the
/// earlier start.
fn merge_later_truncation(queue: &mut Queue, session_id: &str, later: OutputTruncation) {
    match queue.truncations.entry(session_id.to_string()) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(later);
        }
        std::collections::hash_map::Entry::Occupied(mut entry) => {
            let current = entry.get_mut();
            current.dropped_events = current.dropped_events.saturating_add(later.dropped_events);
            current.dropped_bytes = current.dropped_bytes.saturating_add(later.dropped_bytes);
        }
    }
}

fn restore_truncation(queue: &mut Queue, session_id: &str, detached: OutputTruncation) {
    match queue.truncations.entry(session_id.to_string()) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(detached);
        }
        std::collections::hash_map::Entry::Occupied(mut entry) => {
            let current = entry.get_mut();
            current.dropped_events = detached
                .dropped_events
                .saturating_add(current.dropped_events);
            current.dropped_bytes = detached.dropped_bytes.saturating_add(current.dropped_bytes);
            current.created_at = detached.created_at;
        }
    }
}

fn flush_output(
    conn: &Connection,
    coven_home: &std::path::Path,
    privacy: &crate::privacy::CompiledPrivacyConfig,
    output: &mut Option<CoalescedOutput<'_>>,
    committed: &mut usize,
) -> Result<()> {
    if let Some(pending) = output.take() {
        let id = Uuid::new_v4().to_string();
        store::insert_output_event_with_compiled_privacy(
            conn,
            coven_home,
            &id,
            pending.session_id,
            &pending.data,
            pending.created_at,
            privacy,
        )?;
        *committed += 1;
    }
    Ok(())
}

#[cfg(test)]
fn record_exit(
    conn: &Connection,
    coven_home: &std::path::Path,
    session_id: &str,
    result: &PtyRunResult,
    error: Option<&str>,
    created_at: &str,
) -> Result<()> {
    let privacy = crate::privacy::load_compiled_config(coven_home)
        .unwrap_or_else(|_| crate::privacy::CompiledPrivacyConfig::default_shared());
    record_exit_with_privacy(
        conn, coven_home, &privacy, session_id, result, error, created_at,
    )
}

fn record_exit_with_privacy(
    conn: &Connection,
    coven_home: &std::path::Path,
    privacy: &crate::privacy::CompiledPrivacyConfig,
    session_id: &str,
    result: &PtyRunResult,
    error: Option<&str>,
    created_at: &str,
) -> Result<()> {
    if let Some(session) = store::get_session(conn, session_id)? {
        let persisted_status = if session.conversation_id.is_some() && result.status == "completed"
        {
            "idle"
        } else {
            result.status
        };
        let ended = store::update_session_terminal_if_active(
            conn,
            session_id,
            persisted_status,
            result.exit_code,
            created_at,
        )?;
        if ended {
            // The observation commits in this batch, with the exit event.
            let disposition = match result.status {
                "completed" => TerminalOutcome::Succeeded,
                "failed" => TerminalOutcome::Failed,
                _ => TerminalOutcome::Ambiguous,
            };
            let observed_at =
                crate::timestamp::parse_rfc3339(created_at).unwrap_or_else(|_| UtcTime::now());
            crate::automations::terminal_observer::record(
                conn,
                session_id,
                disposition,
                observed_at,
            );
        }
    }
    store::insert_event_with_compiled_privacy(
        conn,
        coven_home,
        &store::EventRecord {
            seq: 0,
            id: Uuid::new_v4().to_string(),
            session_id: session_id.to_string(),
            kind: "exit".to_string(),
            payload_json: serde_json::to_string(&exit_event_payload(result, error))
                .context("failed to serialize exit event payload")?,
            created_at: created_at.to_string(),
        },
        privacy,
        None,
    )
}

/// `{status, exitCode}` plus `error` only when the launcher supplied one, so
/// existing exit payloads stay byte-for-byte unchanged.
fn exit_event_payload(result: &PtyRunResult, error: Option<&str>) -> serde_json::Value {
    let mut payload = json!({
        "status": result.status,
        "exitCode": result.exit_code,
    });
    if let Some(error) = error {
        payload["error"] = serde_json::Value::String(error.to_string());
    }
    payload
}

fn release_capacity(shared: &Arc<Shared>, events: usize, bytes: usize) {
    let mut queue = lock_queue(shared);
    queue.queued_events = queue.queued_events.saturating_sub(events);
    queue.queued_bytes = queue.queued_bytes.saturating_sub(bytes);
    let mut health = lock_health(shared);
    health.queued_events = queue.queued_events;
    health.queued_bytes = queue.queued_bytes;
    shared.available.notify_all();
}

fn complete(batch: &[QueuedEvent], result: std::result::Result<(), String>) {
    for item in batch {
        if let Some(completion) = &item.completion {
            let _ = completion.send(result.clone());
        }
    }
}

fn receive_completion(
    receiver: mpsc::Receiver<std::result::Result<(), String>>,
    context: &'static str,
) -> Result<()> {
    match receiver.recv().context(context)? {
        Ok(()) => Ok(()),
        Err(message) => Err(anyhow!(message)),
    }
}

fn fail_writer(shared: &Arc<Shared>, message: String) -> Vec<QueuedEvent> {
    let mut queue = lock_queue(shared);
    queue.failed = Some(message.clone());
    queue.truncations.clear();
    queue.closing_sessions.clear();
    queue.deferred.clear();
    queue.queued_events = 0;
    queue.queued_bytes = 0;
    let pending = queue.items.drain(..).collect();
    let mut health = lock_health(shared);
    health.state = "failed".to_string();
    health.queued_events = 0;
    health.queued_bytes = 0;
    health.last_error = Some(message);
    shared.available.notify_all();
    pending
}

fn lock_queue(shared: &Arc<Shared>) -> std::sync::MutexGuard<'_, Queue> {
    shared
        .queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_health(shared: &Arc<Shared>) -> std::sync::MutexGuard<'_, EventWriterHealth> {
    shared
        .health
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_deserializes_payload_without_queued_event_count() -> Result<()> {
        let health: EventWriterHealth = serde_json::from_value(serde_json::json!({
            "state": "healthy",
            "queuedBytes": 0,
            "capacityBytes": DEFAULT_CAPACITY_BYTES,
            "droppedOutputEvents": 0,
            "droppedOutputBytes": 0,
            "connectionOpens": 1,
            "transactions": 2,
            "committedEvents": 3
        }))?;

        assert_eq!(health.queued_events, 0);
        Ok(())
    }

    #[test]
    fn event_insert_owns_the_daemon_write_turn_until_commit() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let turns = Arc::new(std::sync::OnceLock::<store::registration::WriteTurns>::new());
        let probe = Arc::clone(&turns);
        let (tx, rx) = mpsc::channel();
        let writer = EventWriter::start_with_capacity_and_setup(
            home.path().to_path_buf(),
            DEFAULT_CAPACITY_BYTES,
            move |conn| {
                conn.update_hook(Some(
                    move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
                        if table == "events" {
                            let held = probe
                                .get()
                                .is_some_and(|gate| gate.try_enter(Duration::ZERO).is_none());
                            let _ = tx.send(held);
                        }
                    },
                ))?;
                Ok(())
            },
        )?;
        let gate = turns.get_or_init(|| writer.write_turns());
        writer.record("s-1", "input", json!({"data": "hello"}))?;
        assert!(rx.try_recv()?);
        assert!(gate.try_enter(Duration::ZERO).is_some());
        assert_eq!(store::list_events(&conn, "s-1")?.len(), 1);
        Ok(())
    }

    #[test]
    fn transient_sqlite_lock_is_retried() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("retry.sqlite");
        let locker = Connection::open(&path)?;
        locker.execute_batch(
            "CREATE TABLE events (id INTEGER PRIMARY KEY);
             BEGIN IMMEDIATE;
             INSERT INTO events DEFAULT VALUES;",
        )?;
        let contender = Connection::open(&path)?;
        contender.busy_timeout(Duration::ZERO)?;
        let mut attempts = 0;

        let inserted = retry_transient_sqlite_lock(
            || {
                attempts += 1;
                if attempts == 2 {
                    locker.execute_batch("ROLLBACK")?;
                }
                contender
                    .execute("INSERT INTO events DEFAULT VALUES", [])
                    .map_err(Into::into)
            },
            3,
            Duration::ZERO,
        )?;

        assert_eq!(inserted, 1);
        assert_eq!(attempts, 2);
        Ok(())
    }

    #[test]
    fn event_writer_transaction_reserves_the_write_slot_before_reads() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("writer-transaction.sqlite");
        let setup = Connection::open(&path)?;
        setup.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE events (id INTEGER);")?;
        drop(setup);

        let mut writer = Connection::open(&path)?;
        writer.busy_timeout(Duration::ZERO)?;
        let contender = Connection::open(&path)?;
        contender.busy_timeout(Duration::ZERO)?;

        let transaction = begin_event_writer_transaction(&mut writer)?;
        let event_count = transaction.query_row("SELECT COUNT(*) FROM events", [], |row| {
            row.get::<_, i64>(0)
        })?;
        assert_eq!(event_count, 0);
        let error = contender
            .execute("INSERT INTO events (id) VALUES (2)", [])
            .expect_err("the event writer must reserve the SQLite write slot");
        assert!(matches!(
            error.sqlite_error_code(),
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
        ));
        transaction.execute("INSERT INTO events (id) VALUES (1)", [])?;
        transaction.commit()?;

        let event_count = writer.query_row("SELECT COUNT(*) FROM events", [], |row| {
            row.get::<_, i64>(0)
        })?;
        assert_eq!(event_count, 1);
        Ok(())
    }

    #[test]
    fn non_lock_sqlite_error_is_not_retried() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        let mut attempts = 0;

        let error = retry_transient_sqlite_lock(
            || {
                attempts += 1;
                conn.execute("INSERT INTO missing_table DEFAULT VALUES", [])
                    .map_err(Into::into)
            },
            3,
            Duration::ZERO,
        )
        .unwrap_err();

        assert_eq!(attempts, 1);
        assert!(format!("{error:#}").contains("no such table"));
        Ok(())
    }

    #[test]
    fn persistent_sqlite_lock_stops_after_attempt_limit() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("persistent-lock.sqlite");
        let locker = Connection::open(&path)?;
        locker.execute_batch(
            "CREATE TABLE events (id INTEGER PRIMARY KEY);
             BEGIN IMMEDIATE;
             INSERT INTO events DEFAULT VALUES;",
        )?;
        let contender = Connection::open(&path)?;
        contender.busy_timeout(Duration::ZERO)?;
        let mut attempts = 0;

        let error = retry_transient_sqlite_lock(
            || {
                attempts += 1;
                contender
                    .execute("INSERT INTO events DEFAULT VALUES", [])
                    .map_err(Into::into)
            },
            3,
            Duration::ZERO,
        )
        .unwrap_err();

        assert_eq!(attempts, 3);
        assert!(is_transient_sqlite_lock(&error));
        Ok(())
    }

    #[test]
    fn queue_health_counts_events_until_completion() {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                items: VecDeque::new(),
                queued_events: 2,
                queued_bytes: EVENT_OVERHEAD_BYTES * 2,
                failed: None,
                shutdown: false,
                truncations: HashMap::new(),
                closing_sessions: HashSet::new(),
                deferred: HashMap::new(),
            }),
            available: Condvar::new(),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
            output_capacity_bytes: DEFAULT_CAPACITY_BYTES - RESERVED_CRITICAL_BYTES,
            health: Mutex::new(EventWriterHealth {
                state: "healthy".to_string(),
                queued_events: 2,
                queued_bytes: EVENT_OVERHEAD_BYTES * 2,
                capacity_bytes: DEFAULT_CAPACITY_BYTES,
                dropped_output_events: 0,
                dropped_output_bytes: 0,
                connection_opens: 0,
                transactions: 0,
                committed_events: 0,
                last_error: None,
            }),
            settlements: settlement_capacity(),
            turns: Default::default(),
        });

        release_capacity(&shared, 1, EVENT_OVERHEAD_BYTES);

        let health = lock_health(&shared);
        assert_eq!(health.queued_events, 1);
        assert_eq!(health.queued_bytes, EVENT_OVERHEAD_BYTES);
    }

    #[test]
    fn accepted_output_updates_queue_health_immediately() -> Result<()> {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                items: VecDeque::new(),
                queued_events: 0,
                queued_bytes: 0,
                failed: None,
                shutdown: false,
                truncations: HashMap::new(),
                closing_sessions: HashSet::new(),
                deferred: HashMap::new(),
            }),
            available: Condvar::new(),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
            output_capacity_bytes: DEFAULT_CAPACITY_BYTES - RESERVED_CRITICAL_BYTES,
            health: Mutex::new(EventWriterHealth {
                state: "healthy".to_string(),
                queued_events: 0,
                queued_bytes: 0,
                capacity_bytes: DEFAULT_CAPACITY_BYTES,
                dropped_output_events: 0,
                dropped_output_bytes: 0,
                connection_opens: 0,
                transactions: 0,
                committed_events: 0,
                last_error: None,
            }),
            settlements: settlement_capacity(),
            turns: Default::default(),
        });
        let writer = EventWriter {
            shared: Arc::clone(&shared),
            _lifecycle: Arc::new(WriterLifecycle {
                shared: Arc::clone(&shared),
                worker: Mutex::new(None),
            }),
        };

        assert!(writer.enqueue_output(
            PendingEvent::Output {
                session_id: "s-1".to_string(),
                data: "hello".to_string(),
                created_at: "2026-08-04T00:00:00Z".to_string(),
            },
            EVENT_OVERHEAD_BYTES + "hello".len()
        )?);

        let queue = lock_queue(&shared);
        assert_eq!(queue.queued_events, 1);
        assert_eq!(queue.queued_bytes, EVENT_OVERHEAD_BYTES + "hello".len());
        drop(queue);

        let health = lock_health(&shared);
        assert_eq!(health.queued_events, 1);
        assert_eq!(health.queued_bytes, EVENT_OVERHEAD_BYTES + "hello".len());
        Ok(())
    }

    #[test]
    fn critical_boundary_prevents_same_session_output_from_overtaking_marker() -> Result<()> {
        let capacity = RESERVED_CRITICAL_BYTES + 1024;
        let blocked_bytes = capacity - 256;
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                items: VecDeque::from([QueuedEvent {
                    event: PendingEvent::Output {
                        session_id: "other".to_string(),
                        data: "blocked".to_string(),
                        created_at: "2026-08-04T00:00:00Z".to_string(),
                    },
                    bytes: blocked_bytes,
                    completion: None,
                }]),
                queued_events: 1,
                queued_bytes: blocked_bytes,
                failed: None,
                shutdown: false,
                truncations: HashMap::from([(
                    "s-1".to_string(),
                    OutputTruncation {
                        dropped_events: 1,
                        dropped_bytes: 2048,
                        created_at: "2026-08-04T00:00:01Z".to_string(),
                    },
                )]),
                closing_sessions: HashSet::new(),
                deferred: HashMap::new(),
            }),
            available: Condvar::new(),
            capacity_bytes: capacity,
            output_capacity_bytes: capacity - RESERVED_CRITICAL_BYTES,
            health: Mutex::new(EventWriterHealth {
                state: "pressured".to_string(),
                queued_events: 1,
                queued_bytes: blocked_bytes,
                capacity_bytes: capacity,
                dropped_output_events: 1,
                dropped_output_bytes: 2048,
                connection_opens: 0,
                transactions: 0,
                committed_events: 0,
                last_error: None,
            }),
            settlements: settlement_capacity(),
            turns: Default::default(),
        });
        let writer = EventWriter {
            shared: Arc::clone(&shared),
            _lifecycle: Arc::new(WriterLifecycle {
                shared: Arc::clone(&shared),
                worker: Mutex::new(None),
            }),
        };
        let critical_writer = writer.clone();
        let critical = thread::spawn(move || {
            critical_writer.enqueue_critical(
                PendingEvent::Record {
                    record: store::EventRecord {
                        seq: 0,
                        id: "critical".to_string(),
                        session_id: "s-1".to_string(),
                        kind: "tool_result".to_string(),
                        payload_json: "{}".to_string(),
                        created_at: "2026-08-04T00:00:02Z".to_string(),
                    },
                    request_adoption_id: None,
                },
                EVENT_OVERHEAD_BYTES,
            )
        });

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if lock_queue(&shared).closing_sessions.contains("s-1") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "critical event did not claim its session boundary"
            );
            thread::sleep(Duration::from_millis(1));
        }

        assert!(!writer.enqueue_output(
            PendingEvent::Output {
                session_id: "s-1".to_string(),
                data: "later".to_string(),
                created_at: "2026-08-04T00:00:03Z".to_string(),
            },
            EVENT_OVERHEAD_BYTES + "later".len(),
        )?);

        {
            let mut queue = lock_queue(&shared);
            queue.items.clear();
            queue.queued_events = 0;
            queue.queued_bytes = 0;
            shared.available.notify_all();
        }

        let queued = loop {
            let mut queue = lock_queue(&shared);
            if queue.items.len() == 2 {
                queue.queued_events = 0;
                queue.queued_bytes = 0;
                break queue.items.drain(..).collect::<Vec<_>>();
            }
            drop(queue);
            assert!(
                Instant::now() < deadline,
                "critical boundary events were not queued"
            );
            thread::sleep(Duration::from_millis(1));
        };

        assert_eq!(
            queued
                .iter()
                .map(|item| match &item.event {
                    PendingEvent::Record { record, .. } => record.kind.as_str(),
                    _ => "unexpected",
                })
                .collect::<Vec<_>>(),
            ["output_truncated", "tool_result"]
        );
        let marker = match &queued[0].event {
            PendingEvent::Record { record, .. } => {
                serde_json::from_str::<serde_json::Value>(&record.payload_json)?
            }
            _ => unreachable!("first boundary event must be the truncation marker"),
        };
        assert_eq!(marker["droppedEvents"], 1);
        assert_eq!(marker["droppedBytes"], 2048);
        let queue = lock_queue(&shared);
        let later_episode = queue
            .truncations
            .get("s-1")
            .expect("output after the claimed boundary starts the next episode");
        assert_eq!(later_episode.dropped_events, 1);
        assert_eq!(later_episode.dropped_bytes, 5);
        drop(queue);

        complete(&queued, Ok(()));
        critical.join().expect("critical producer panicked")?;
        assert!(!lock_queue(&shared).closing_sessions.contains("s-1"));
        Ok(())
    }

    #[test]
    fn an_exit_closes_the_sessions_coven_call_with_its_final_reply() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let call_id =
            crate::coven_calls::emit_running(home.path(), "nova", "sage", "Research", Some("s-1"))?;
        let writer = EventWriter::start(home.path().to_path_buf())?;
        let reply = json!({
            "type": "assistant",
            "message": { "role": "assistant", "content": [{ "type": "text", "text": "Found it." }] },
        });
        assert!(writer.record_output("s-1", format!("{reply}\n"))?);

        writer.record_exit(
            "s-1",
            PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
        )?;

        drop(writer);
        let call = crate::coven_calls::load_calls(home.path())?
            .into_iter()
            .find(|call| call.id == call_id)
            .expect("call is in the ledger");
        let ended = store::get_session(&conn, "s-1")?
            .expect("session")
            .updated_at;
        assert_eq!(call.status, "completed");
        assert_eq!(call.ended_at.as_deref(), Some(ended.as_str()));
        assert_eq!(call.artifact.as_deref(), Some("Found it."));
        Ok(())
    }

    #[test]
    fn a_failed_exit_closes_the_sessions_coven_call_as_failed() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let call_id =
            crate::coven_calls::emit_running(home.path(), "nova", "sage", "Research", Some("s-1"))?;
        let writer = EventWriter::start(home.path().to_path_buf())?;

        writer.record_exit(
            "s-1",
            PtyRunResult {
                status: "failed",
                exit_code: Some(2),
            },
        )?;

        drop(writer);
        let call = crate::coven_calls::load_calls(home.path())?
            .into_iter()
            .find(|call| call.id == call_id)
            .expect("call is in the ledger");
        assert_eq!(call.status, "failed");
        assert!(call.ended_at.is_some());
        assert_eq!(call.artifact, None);
        Ok(())
    }

    #[test]
    fn blocked_settlement_does_not_block_events_and_exits_settle_in_order() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        for id in ["s-1", "s-2", "s-3"] {
            store::insert_session(&conn, &session(id))?;
        }
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writer = EventWriter::start_with_workers(
            home.path().to_path_buf(),
            RESERVED_CRITICAL_BYTES + 1024,
            |_| Ok(()),
            move |home, conn, id| {
                entered_tx.send(id.to_string()).unwrap();
                if id == "s-1" {
                    let _ = release_rx.recv();
                }
                crate::coven_calls::settle_session_or_warn(home, conn, id, None);
            },
        )?;
        let first = writer.clone();
        let (first_tx, first_rx) = mpsc::channel();
        let first_exit = thread::spawn(move || {
            let _ = first_tx.send(first.record_exit(
                "s-1",
                PtyRunResult {
                    status: "completed",
                    exit_code: Some(0),
                },
            ));
        });
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(15))?, "s-1");

        let second = writer.clone();
        let second_exit = thread::spawn(move || {
            second.record_exit(
                "s-2",
                PtyRunResult {
                    status: "completed",
                    exit_code: Some(0),
                },
            )
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        let second_committed = loop {
            if store::get_session(&conn, "s-2")?.is_some_and(|s| s.status == "completed") {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(10));
        };
        let other = writer.clone();
        let (progress_tx, progress_rx) = mpsc::channel();
        let progress = thread::spawn(move || {
            let result = (|| -> Result<bool> {
                other.record("s-1", "input", json!({"data": "independent"}))?;
                other.record("s-3", "kill", json!({}))?;
                other.record_output("s-3", "live output".to_string())
            })();
            let _ = progress_tx.send(result);
        });
        // A hang guard, not a latency contract: settlement is held until we
        // release it below, so event progress must not depend on that release.
        let progress_result = progress_rx.recv_timeout(Duration::from_secs(15));
        let first_pending = first_rx.try_recv().is_err();
        let second_not_settling = entered_rx.try_recv().is_err();
        release_tx.send(())?;
        progress.join().expect("event producer panicked");
        first_exit.join().expect("first exit producer panicked");
        second_exit.join().expect("second exit producer panicked")?;
        assert!(second_committed, "second exit was not committed");
        assert!(
            progress_result??,
            "pending settlements must not consume output capacity"
        );
        assert!(first_pending, "exit returned before its settlement attempt");
        first_rx.recv_timeout(Duration::from_secs(15))??;
        assert!(second_not_settling);
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(15))?, "s-2");
        drop(writer);
        assert_eq!(store::list_events(&conn, "s-3")?.len(), 2);
        Ok(())
    }

    #[test]
    fn concurrent_stop_reconciles_exit_settlement_without_blocking_other_sessions() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        for id in ["s-1", "s-2"] {
            store::insert_session(&conn, &session(id))?;
        }
        let call_id =
            crate::coven_calls::emit_running(home.path(), "nova", "sage", "Research", Some("s-1"))?;
        let killed_at = "2026-12-29T10:00:00.000Z";
        store::update_session_status(&conn, "s-1", "killed", None, killed_at)?;

        let (committed_tx, committed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writer = EventWriter::start_with_workers(
            home.path().to_path_buf(),
            RESERVED_CRITICAL_BYTES + 1024,
            |_| Ok(()),
            move |home, conn, id| {
                if id == "s-1" {
                    let _ = crate::coven_calls::settle_session_with_refresh_hook(
                        home,
                        conn,
                        id,
                        None,
                        || {
                            committed_tx.send(()).unwrap();
                            let _ = release_rx.recv();
                        },
                    );
                } else {
                    crate::coven_calls::settle_session_or_warn(home, conn, id, None);
                }
            },
        )?;

        let exit_writer = writer.clone();
        let exit_thread = thread::spawn(move || {
            exit_writer.record_exit(
                "s-1",
                PtyRunResult {
                    status: "failed",
                    exit_code: Some(137),
                },
            )
        });

        committed_rx.recv_timeout(Duration::from_secs(15))?;

        // Independent session events commit freely while s-1's exit settlement is paused.
        assert!(writer.record_output("s-2", "still running".to_string())?);
        writer.record("s-2", "input", json!({"data": "ping"}))?;

        // Stop arrives as the second settler and must reconcile the compatibility copy.
        crate::coven_calls::settle_session_or_warn(home.path(), &conn, "s-1", None);
        let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(
            home.path().join(crate::coven_calls::CALLS_FILE),
        )?)?;
        let call = raw["calls"]
            .as_array()
            .expect("calls array")
            .iter()
            .find(|entry| entry["id"] == call_id)
            .expect("s-1 call in compatibility copy");
        assert_eq!(call["status"], "cancelled", "{call}");
        assert_eq!(call["endedAt"], killed_at, "{call}");

        release_tx.send(())?;
        exit_thread.join().expect("exit thread panicked")?;
        drop(writer);

        assert_eq!(store::list_events(&conn, "s-2")?.len(), 2);
        let (rev, copied_rev): (i64, i64) = conn.query_row(
            "SELECT revision, copied_revision FROM coven_calls_copy WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(rev, copied_rev);
        Ok(())
    }

    #[test]
    fn last_writer_drop_drains_accepted_events() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let writer = EventWriter::start(home.path().to_path_buf())?;
        let clone = writer.clone();
        drop(writer);
        assert!(clone.record_output("s-1", "last output".to_string())?);
        drop(clone);
        let events = store::list_events(&conn, "s-1")?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "output");
        Ok(())
    }

    #[test]
    fn saturated_settlements_do_not_reserve_event_capacity_or_boundaries() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        for id in ["s-1", "s-2"] {
            store::insert_session(&conn, &session(id))?;
        }
        let writer = EventWriter::start_with_capacity(
            home.path().to_path_buf(),
            RESERVED_CRITICAL_BYTES + 1024,
        )?;
        let capacity = Arc::clone(&writer.shared.settlements);
        *capacity.pending.lock().unwrap() = MAX_PENDING_SETTLEMENTS;
        let permits: Vec<_> = (0..MAX_PENDING_SETTLEMENTS)
            .map(|_| SettlementPermit(Arc::clone(&capacity)))
            .collect();
        let exiting = writer.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let exit = thread::spawn(move || {
            started_tx.send(()).unwrap();
            exiting.record_exit(
                "s-1",
                PtyRunResult {
                    status: "completed",
                    exit_code: Some(0),
                },
            )
        });
        started_rx.recv_timeout(Duration::from_secs(15))?;
        let other = writer.clone();
        let (progress_tx, progress_rx) = mpsc::channel();
        let progress = thread::spawn(move || {
            let result = (|| -> Result<bool> {
                other.record("s-1", "input", json!({}))?;
                other.record("s-2", "kill", json!({}))?;
                other.record_output("s-2", "output".to_string())
            })();
            let _ = progress_tx.send(result);
        });
        // A hang guard: the exit cannot acquire a permit until after this wait.
        let result = progress_rx.recv_timeout(Duration::from_secs(15));
        drop(permits);
        progress.join().expect("event producer panicked");
        exit.join().expect("exit producer panicked")?;
        assert!(result??, "settlement saturation must not reject output");
        Ok(())
    }

    #[test]
    fn shutdown_waits_for_settlement_and_survives_settlement_panic() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        for id in ["s-1", "s-2"] {
            store::insert_session(&conn, &session(id))?;
        }
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writer = EventWriter::start_with_workers(
            home.path().to_path_buf(),
            DEFAULT_CAPACITY_BYTES,
            |_| Ok(()),
            move |_, _, id| {
                entered_tx.send(id.to_string()).unwrap();
                if id == "s-1" {
                    let _ = release_rx.recv();
                    panic!("injected settlement failure");
                }
            },
        )?;
        let queue_exit = |id: &str| -> Result<()> {
            let capacity = Arc::clone(&writer.shared.settlements);
            *capacity.pending.lock().unwrap() += 1;
            let (settlement_completion, _) = mpsc::sync_channel(1);
            writer.enqueue_critical(
                PendingEvent::Exit {
                    session_id: id.to_string(),
                    result: PtyRunResult {
                        status: "completed",
                        exit_code: Some(0),
                    },
                    _settlement_permit: SettlementPermit(capacity),
                    settlement_completion,
                    error: None,
                    created_at: crate::api::current_timestamp(),
                },
                EVENT_OVERHEAD_BYTES,
            )
        };
        queue_exit("s-1")?;
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(15))?, "s-1");
        queue_exit("s-2")?;
        let (done_tx, done_rx) = mpsc::channel();
        let shutdown = thread::spawn(move || {
            drop(writer);
            let _ = done_tx.send(());
        });
        let early_shutdown = done_rx.try_recv().is_ok();
        release_tx.send(())?;
        shutdown.join().expect("shutdown panicked");
        assert!(!early_shutdown);
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(15))?, "s-2");
        done_rx.recv_timeout(Duration::from_secs(15))?;
        Ok(())
    }

    #[test]
    fn reserved_record_splits_output_arriving_before_action_completion() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let writer = EventWriter::start_with_capacity(
            home.path().to_path_buf(),
            RESERVED_CRITICAL_BYTES + 1024,
        )?;

        assert!(!writer.record_output("s-1", "a".repeat(2048))?);
        let reservation = writer.reserve_record("s-1", "input", json!({ "data": "ls\n" }), None)?;
        assert!(!writer.record_output("s-1", "b".repeat(3072))?);
        reservation.commit()?;
        assert!(writer.record_output("s-1", "recovered".to_string())?);
        writer.record_exit(
            "s-1",
            PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
        )?;

        let events = store::list_events(&conn, "s-1")?;
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            [
                "output_truncated",
                "input",
                "output_truncated",
                "output",
                "exit",
            ],
        );
        assert_truncation(&events[0], 1, 2048)?;
        assert_truncation(&events[2], 1, 3072)?;
        Ok(())
    }

    #[test]
    fn cancelled_record_restores_one_contiguous_output_episode() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let writer = EventWriter::start_with_capacity(
            home.path().to_path_buf(),
            RESERVED_CRITICAL_BYTES + 1024,
        )?;

        assert!(!writer.record_output("s-1", "a".repeat(2048))?);
        let reservation = writer.reserve_record("s-1", "input", json!({ "data": "ls\n" }), None)?;
        assert!(!writer.record_output("s-1", "b".repeat(3072))?);
        reservation.cancel();
        assert!(writer.record_output("s-1", "recovered".to_string())?);
        writer.record_exit(
            "s-1",
            PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
        )?;

        let events = store::list_events(&conn, "s-1")?;
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            ["output_truncated", "output", "exit"],
        );
        assert_truncation(&events[0], 2, 5120)?;
        Ok(())
    }

    fn output_text(events: &[store::EventRecord]) -> String {
        events
            .iter()
            .filter(|event| event.kind == "output")
            .map(|event| {
                serde_json::from_str::<serde_json::Value>(&event.payload_json).unwrap()["data"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    fn kinds(events: &[store::EventRecord]) -> Vec<&str> {
        events.iter().map(|event| event.kind.as_str()).collect()
    }

    fn exit(writer: &EventWriter) -> Result<()> {
        writer.record_exit(
            "s-1",
            PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
        )
    }

    #[test]
    fn output_answering_an_uncommitted_input_lands_after_it() -> Result<()> {
        // A stream harness answers stdin within milliseconds, before the input
        // commits; with room in the queue that answer must not be dropped.
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let writer = EventWriter::start(home.path().to_path_buf())?;

        let reservation = writer.reserve_record("s-1", "input", json!({ "data": "hi\n" }), None)?;
        assert!(writer.record_output("s-1", "system/init ".to_string())?);
        assert!(writer.record_output("s-1", "answer ".to_string())?);
        reservation.commit()?;
        assert!(writer.record_output("s-1", "later".to_string())?);
        exit(&writer)?;

        let events = store::list_events(&conn, "s-1")?;
        assert_eq!(kinds(&events)[0], "input");
        assert!(!kinds(&events).contains(&"output_truncated"));
        assert_eq!(output_text(&events), "system/init answer later");
        assert_eq!(writer.health().dropped_output_events, 0);
        Ok(())
    }

    #[test]
    fn output_held_by_a_rejected_input_follows_the_earlier_episode() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let writer = EventWriter::start_with_capacity(
            home.path().to_path_buf(),
            RESERVED_CRITICAL_BYTES + 4096,
        )?;

        assert!(!writer.record_output("s-1", "a".repeat(5000))?);
        let reservation = writer.reserve_record("s-1", "input", json!({ "data": "ls\n" }), None)?;
        assert!(writer.record_output("s-1", "held".to_string())?);
        reservation.cancel();
        assert!(writer.record_output("s-1", "after".to_string())?);
        exit(&writer)?;

        let events = store::list_events(&conn, "s-1")?;
        assert_eq!(kinds(&events)[0], "output_truncated");
        assert_truncation(&events[0], 1, 5000)?;
        assert_eq!(&kinds(&events)[1..], ["output", "exit"]);
        assert_eq!(output_text(&events), "heldafter");
        Ok(())
    }

    #[test]
    fn held_output_is_bounded_and_drops_after_it_stay_behind_it() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let writer = EventWriter::start(home.path().to_path_buf())?;

        let reservation = writer.reserve_record("s-1", "input", json!({ "data": "go\n" }), None)?;
        assert!(writer.record_output("s-1", "first".to_string())?);
        let flood = "x".repeat(MAX_DEFERRED_BYTES);
        assert!(
            !writer.record_output("s-1", flood)?,
            "beyond the hold bound"
        );
        assert!(
            !writer.record_output("s-1", "small".to_string())?,
            "after a drop, nothing is held ahead of its marker"
        );
        reservation.commit()?;
        assert!(writer.record_output("s-1", "recovered".to_string())?);
        exit(&writer)?;

        let events = store::list_events(&conn, "s-1")?;
        assert_eq!(
            kinds(&events),
            ["input", "output", "output_truncated", "output", "exit"]
        );
        assert_truncation(&events[2], 2, (MAX_DEFERRED_BYTES + "small".len()) as u64)?;
        assert_eq!(output_text(&events), "firstrecovered");
        Ok(())
    }

    fn assert_truncation(
        event: &store::EventRecord,
        dropped_events: u64,
        dropped_bytes: u64,
    ) -> Result<()> {
        let payload: serde_json::Value = serde_json::from_str(&event.payload_json)?;
        assert_eq!(payload["droppedEvents"], dropped_events);
        assert_eq!(payload["droppedBytes"], dropped_bytes);
        Ok(())
    }

    fn session(id: &str) -> store::SessionRecord {
        store::SessionRecord {
            id: id.to_string(),
            project_root: "/repo".to_string(),
            harness: "codex".to_string(),
            title: id.to_string(),
            status: "running".to_string(),
            exit_code: None,
            archived_at: None,
            created_at: "2026-08-04T00:00:00Z".to_string(),
            updated_at: "2026-08-04T00:00:00Z".to_string(),
            conversation_id: None,
            familiar_id: None,
            execution_binding: None,
            labels: Vec::new(),
            visibility: "private".to_string(),
            external: false,
            transcript_path: None,
        }
    }

    #[test]
    fn coalesces_output_and_flushes_it_before_exit() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let writer = EventWriter::start(home.path().to_path_buf())?;
        assert!(writer.record_output("s-1", "hello ".to_string())?);
        assert!(writer.record_output("s-1", "world".to_string())?);
        writer.record_exit(
            "s-1",
            PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
        )?;
        let events = store::list_events(&conn, "s-1")?;
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, "output");
        assert!(events[0].payload_json.contains("hello world"));
        assert_eq!(events[1].kind, "exit");
        assert_eq!(
            store::get_session(&conn, "s-1")?.unwrap().status,
            "completed"
        );
        Ok(())
    }

    #[test]
    fn terminal_exit_transitions_created_or_running() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        let mut created = session("created-session");
        created.status = "created".to_string();
        store::insert_session(&conn, &created)?;
        store::insert_session(&conn, &session("running-session"))?;
        let writer = EventWriter::start(home.path().to_path_buf())?;

        writer.record_exit(
            "created-session",
            PtyRunResult {
                status: "failed",
                exit_code: Some(1),
            },
        )?;
        writer.record_exit(
            "running-session",
            PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
        )?;

        let created = store::get_session(&conn, "created-session")?.expect("created session");
        assert_eq!(created.status, "failed");
        assert_eq!(created.exit_code, Some(1));
        let running = store::get_session(&conn, "running-session")?.expect("running session");
        assert_eq!(running.status, "completed");
        assert_eq!(running.exit_code, Some(0));
        Ok(())
    }

    #[test]
    fn exit_event_payload_carries_optional_error_text() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("plain-exit"))?;
        store::insert_session(&conn, &session("explained-exit"))?;
        let writer = EventWriter::start(home.path().to_path_buf())?;

        writer.record_exit(
            "plain-exit",
            PtyRunResult {
                status: "failed",
                exit_code: Some(1),
            },
        )?;
        writer.record_exit_with_error(
            "explained-exit",
            PtyRunResult {
                status: "failed",
                exit_code: Some(1),
            },
            Some("coven-code exited with code 1: provider refused".to_string()),
        )?;

        let plain = store::list_events(&conn, "plain-exit")?;
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].kind, "exit");
        let plain_payload: serde_json::Value = serde_json::from_str(&plain[0].payload_json)?;
        assert_eq!(
            plain_payload,
            serde_json::json!({ "status": "failed", "exitCode": 1 }),
            "an exit without an explanation keeps the existing payload shape"
        );

        let explained = store::list_events(&conn, "explained-exit")?;
        assert_eq!(explained.len(), 1);
        assert_eq!(explained[0].kind, "exit");
        let explained_payload: serde_json::Value =
            serde_json::from_str(&explained[0].payload_json)?;
        assert_eq!(
            explained_payload,
            serde_json::json!({
                "status": "failed",
                "exitCode": 1,
                "error": "coven-code exited with code 1: provider refused",
            })
        );
        Ok(())
    }

    #[test]
    fn terminal_exit_rejects_nonterminal_status() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;

        let error = record_exit(
            &conn,
            home.path(),
            "s-1",
            &PtyRunResult {
                status: "running",
                exit_code: None,
            },
            None,
            "2026-08-04T00:01:00Z",
        )
        .expect_err("terminal exit must reject a nonterminal status");

        assert!(error.to_string().contains("terminal session status"));
        Ok(())
    }

    #[test]
    fn flushes_live_output_after_the_coalesce_window() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let writer = EventWriter::start(home.path().to_path_buf())?;
        assert!(writer.record_output("s-1", "still running".to_string())?);

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let events = store::list_events(&conn, "s-1")?;
            if events.iter().any(|event| event.kind == "output") {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "live output did not flush");
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    #[test]
    fn one_connection_and_batched_transactions_handle_noisy_output() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        for id in 0..8 {
            store::insert_session(&conn, &session(&format!("s-{id}")))?;
        }
        let writer = EventWriter::start_with_capacity(home.path().to_path_buf(), 512 * 1024)?;
        for index in 0..128 {
            assert!(writer.record_output(&format!("s-{}", index % 8), "x".repeat(256))?);
        }
        for id in 0..8 {
            writer.record_exit(
                &format!("s-{id}"),
                PtyRunResult {
                    status: "completed",
                    exit_code: Some(0),
                },
            )?;
        }
        let health = writer.health();
        assert_eq!(health.connection_opens, 1);
        // The old path opened a connection and committed once per callback
        // (136 times here).  This stays well below the issue's 80% reduction
        // target even though terminal events synchronously acknowledge.
        assert!(
            health.transactions <= 16,
            "expected batching, got {health:?}"
        );
        assert_eq!(health.dropped_output_events, 0);
        Ok(())
    }

    #[test]
    fn pressure_is_visible_when_raw_output_exceeds_its_budget() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let writer = EventWriter::start_with_capacity(
            home.path().to_path_buf(),
            RESERVED_CRITICAL_BYTES + 1024,
        )?;
        assert!(!writer.record_output("s-1", "x".repeat(2048))?);
        let health = writer.health();
        assert_eq!(health.state, "pressured");
        assert_eq!(health.dropped_output_events, 1);
        assert_eq!(health.queued_events, 0);
        assert_eq!(health.queued_bytes, 0);
        writer.record_exit(
            "s-1",
            PtyRunResult {
                status: "failed",
                exit_code: Some(1),
            },
        )?;
        Ok(())
    }

    #[test]
    fn exit_closes_pressure_episode_before_terminal_event() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let writer = EventWriter::start_with_capacity(
            home.path().to_path_buf(),
            RESERVED_CRITICAL_BYTES + 1024,
        )?;

        assert!(!writer.record_output("s-1", "x".repeat(2048))?);
        writer.record_exit(
            "s-1",
            PtyRunResult {
                status: "failed",
                exit_code: Some(1),
            },
        )?;

        let events = store::list_events(&conn, "s-1")?;
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            ["output_truncated", "exit"]
        );
        let marker_payload: serde_json::Value = serde_json::from_str(&events[0].payload_json)?;
        assert_eq!(marker_payload["droppedEvents"], 1);
        assert_eq!(marker_payload["droppedBytes"], 2048);
        Ok(())
    }

    #[test]
    fn pressure_episodes_are_isolated_per_session() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        store::insert_session(&conn, &session("s-2"))?;
        let writer = EventWriter::start_with_capacity(
            home.path().to_path_buf(),
            RESERVED_CRITICAL_BYTES + 1024,
        )?;

        assert!(!writer.record_output("s-1", "x".repeat(2048))?);
        assert!(!writer.record_output("s-2", "x".repeat(3072))?);
        writer.record_exit(
            "s-1",
            PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
        )?;
        writer.record_exit(
            "s-2",
            PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
        )?;

        for (session_id, dropped_bytes) in [("s-1", 2048), ("s-2", 3072)] {
            let events = store::list_events(&conn, session_id)?;
            assert_eq!(events[0].kind, "output_truncated");
            let marker_payload: serde_json::Value = serde_json::from_str(&events[0].payload_json)?;
            assert_eq!(marker_payload["droppedEvents"], 1);
            assert_eq!(marker_payload["droppedBytes"], dropped_bytes);
            assert_eq!(events[1].kind, "exit");
        }
        Ok(())
    }

    #[test]
    fn direct_session_records_split_truncation_episodes() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let writer = EventWriter::start_with_capacity(
            home.path().to_path_buf(),
            RESERVED_CRITICAL_BYTES + 1024,
        )?;

        assert!(!writer.record_output("s-1", "x".repeat(2048))?);
        writer.record("s-1", "input", json!({ "value": "input" }))?;

        assert!(!writer.record_output("s-1", "x".repeat(2048))?);
        assert!(!writer.record_output("s-1", "x".repeat(3072))?);
        writer.record("s-1", "kill", json!({ "signal": "SIGTERM" }))?;

        assert!(!writer.record_output("s-1", "x".repeat(2048))?);
        writer.record("s-1", "cast", json!({ "spell": "cast" }))?;

        assert!(!writer.record_output("s-1", "x".repeat(2048))?);
        assert!(writer.record_output("s-1", "recovered".to_string())?);
        writer.record_exit(
            "s-1",
            PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
        )?;

        let events = store::list_events(&conn, "s-1")?;
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            [
                "output_truncated",
                "input",
                "output_truncated",
                "kill",
                "output_truncated",
                "cast",
                "output_truncated",
                "output",
                "exit",
            ]
        );

        for (event_index, dropped_events, dropped_bytes) in
            [(0, 1, 2048), (2, 2, 5120), (4, 1, 2048), (6, 1, 2048)]
        {
            let marker_payload: serde_json::Value =
                serde_json::from_str(&events[event_index].payload_json)?;
            assert_eq!(marker_payload["droppedEvents"], dropped_events);
            assert_eq!(marker_payload["droppedBytes"], dropped_bytes);
        }
        Ok(())
    }

    #[test]
    fn oversized_critical_event_commits_marker_before_waiting_for_its_own_capacity() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let capacity = RESERVED_CRITICAL_BYTES + 1024;
        let writer = EventWriter::start_with_capacity(home.path().to_path_buf(), capacity)?;

        assert!(!writer.record_output("s-1", "x".repeat(2048))?);
        let record = store::EventRecord {
            seq: 0,
            id: "event".to_string(),
            session_id: "s-1".to_string(),
            kind: "error".to_string(),
            payload_json: "{}".to_string(),
            created_at: "2026-08-04T00:00:00Z".to_string(),
        };
        writer.enqueue_critical(
            PendingEvent::Record {
                record,
                request_adoption_id: None,
            },
            capacity - 1,
        )?;

        let events = store::list_events(&conn, "s-1")?;
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            ["output_truncated", "error"]
        );
        Ok(())
    }

    #[test]
    fn recovered_output_is_preceded_by_one_exact_truncation_marker() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let writer = EventWriter::start_with_capacity(
            home.path().to_path_buf(),
            RESERVED_CRITICAL_BYTES + 1024,
        )?;

        assert!(!writer.record_output("s-1", "x".repeat(2048))?);
        assert!(!writer.record_output("s-1", "x".repeat(3072))?);
        assert!(writer.record_output("s-1", "recovered".to_string())?);
        writer.record_exit(
            "s-1",
            PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
        )?;

        let events = store::list_events(&conn, "s-1")?;
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            ["output_truncated", "output", "exit"]
        );
        let marker_payload: serde_json::Value = serde_json::from_str(&events[0].payload_json)?;
        assert_eq!(marker_payload["droppedEvents"], 2);
        assert_eq!(marker_payload["droppedBytes"], 5120);
        assert!(events[0].created_at <= events[1].created_at);
        Ok(())
    }

    #[test]
    fn accepted_output_without_pressure_has_no_truncation_marker() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        let writer = EventWriter::start_with_capacity(
            home.path().to_path_buf(),
            RESERVED_CRITICAL_BYTES + 1024,
        )?;

        assert!(writer.record_output("s-1", "accepted".to_string())?);
        writer.record_exit(
            "s-1",
            PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
        )?;

        let events = store::list_events(&conn, "s-1")?;
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            ["output", "exit"]
        );
        Ok(())
    }

    #[test]
    fn sqlite_full_latches_failure_and_recovers_after_restart() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join(STORE_FILE_NAME);
        let setup = store::open_store(&path)?;
        store::insert_session(&setup, &session("s-1"))?;
        setup.execute_batch(
            "PRAGMA wal_checkpoint(TRUNCATE);
             VACUUM;
             PRAGMA wal_checkpoint(TRUNCATE);",
        )?;
        let page_count: i64 = setup.query_row("PRAGMA page_count", [], |row| row.get(0))?;
        let freelist_count: i64 = setup.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
        assert_eq!(freelist_count, 0, "fixture must have no reusable pages");
        drop(setup);

        let writer = EventWriter::start_with_capacity_and_setup(
            home.path().to_path_buf(),
            DEFAULT_CAPACITY_BYTES,
            move |conn| {
                conn.pragma_update(None, "max_page_count", page_count)?;
                let capped: i64 = conn.query_row("PRAGMA max_page_count", [], |row| row.get(0))?;
                anyhow::ensure!(capped == page_count, "SQLite refused the test page cap");
                Ok(())
            },
        )?;
        let error = writer
            .record("s-1", "output", json!({ "data": "x".repeat(512 * 1024) }))
            .expect_err("a capped database must reject a growing transaction");
        assert!(format!("{error:#}").contains("SQLITE_FULL"), "{error:#}");

        let failed = writer.health();
        assert_eq!(failed.state, "failed");
        assert_eq!(failed.queued_events, 0);
        assert_eq!(failed.queued_bytes, 0);
        assert!(
            failed
                .last_error
                .as_deref()
                .is_some_and(|message| message.contains("SQLITE_FULL")),
            "{failed:?}"
        );
        let latched = writer
            .record("s-1", "output", json!({ "data": "still blocked" }))
            .expect_err("the failed writer must remain latched");
        assert!(format!("{latched:#}").contains("SQLITE_FULL"));

        let recovered = EventWriter::start(home.path().to_path_buf())?;
        recovered.record("s-1", "output", json!({ "data": "recovered" }))?;
        let events = store::list_events(&store::open_store(&path)?, "s-1")?;
        assert_eq!(events.len(), 1, "failed transaction must remain atomic");
        assert!(events[0].payload_json.contains("recovered"));
        assert_eq!(recovered.health().state, "healthy");
        Ok(())
    }

    #[test]
    fn writer_failure_drains_queued_critical_completions() {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                items: VecDeque::new(),
                queued_events: 1,
                queued_bytes: EVENT_OVERHEAD_BYTES,
                failed: None,
                shutdown: false,
                truncations: HashMap::new(),
                closing_sessions: HashSet::new(),
                deferred: HashMap::new(),
            }),
            available: Condvar::new(),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
            output_capacity_bytes: DEFAULT_CAPACITY_BYTES - RESERVED_CRITICAL_BYTES,
            health: Mutex::new(EventWriterHealth {
                state: "healthy".to_string(),
                queued_events: 1,
                queued_bytes: EVENT_OVERHEAD_BYTES,
                capacity_bytes: DEFAULT_CAPACITY_BYTES,
                dropped_output_events: 0,
                dropped_output_bytes: 0,
                connection_opens: 0,
                transactions: 0,
                committed_events: 0,
                last_error: None,
            }),
            settlements: settlement_capacity(),
            turns: Default::default(),
        });
        let (completion, receiver) = mpsc::sync_channel(1);
        lock_queue(&shared).items.push_back(QueuedEvent {
            event: PendingEvent::Record {
                record: store::EventRecord {
                    seq: 0,
                    id: "event".to_string(),
                    session_id: "s-1".to_string(),
                    kind: "error".to_string(),
                    payload_json: "{}".to_string(),
                    created_at: "2026-08-04T00:00:00Z".to_string(),
                },
                request_adoption_id: None,
            },
            bytes: EVENT_OVERHEAD_BYTES,
            completion: Some(completion),
        });

        let pending = fail_writer(&shared, "simulated failure".to_string());
        complete(
            &pending,
            Err("event writer stopped after a commit failure".to_string()),
        );

        assert!(receiver
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .is_err());
        assert!(lock_queue(&shared).items.is_empty());
        let health = lock_health(&shared);
        assert_eq!(health.state, "failed");
        assert_eq!(health.queued_events, 0);
        assert_eq!(health.queued_bytes, 0);
    }

    #[test]
    fn a_runtime_authority_exit_commits_its_terminal_evidence_with_the_exit_event() {
        use crate::automations::terminal_observer::test_support::{seed, SESSION_ID};
        let temp = tempfile::tempdir().unwrap();
        let conn = seed(temp.path(), true);
        let transaction = conn.unchecked_transaction().unwrap();
        record_exit(
            &transaction,
            temp.path(),
            SESSION_ID,
            &PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
            None,
            "2026-09-03T12:30:00.000Z",
        )
        .unwrap();
        transaction.commit().unwrap();
        let (disposition, exits): (String, i64) = conn
            .query_row(
                "SELECT
                    (SELECT json_extract(canonical_json, '$.disposition')
                     FROM automation_runtime_terminal_evidence WHERE session_id = ?1),
                    (SELECT COUNT(*) FROM events WHERE session_id = ?1 AND kind = 'exit')",
                [SESSION_ID],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((disposition.as_str(), exits), ("succeeded", 1));
    }

    #[test]
    fn an_exit_that_lost_the_race_to_end_its_session_observes_nothing() {
        use crate::automations::terminal_observer::test_support::{seed, SESSION_ID};
        let temp = tempfile::tempdir().unwrap();
        let conn = seed(temp.path(), true);
        // A confirmed stop ended the session first.
        store::update_session_terminal_if_active(
            &conn,
            SESSION_ID,
            "killed",
            None,
            "2026-09-03T12:29:00.000Z",
        )
        .unwrap();
        record_exit(
            &conn,
            temp.path(),
            SESSION_ID,
            &PtyRunResult {
                status: "failed",
                exit_code: Some(1),
            },
            None,
            "2026-09-03T12:30:00.000Z",
        )
        .unwrap();
        let evidence: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_runtime_terminal_evidence",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(evidence, 0);
        assert!(!crate::daemon::daemon_recovery_log_path(temp.path()).exists());
    }
}
