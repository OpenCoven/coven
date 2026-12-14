//! Daemon-side automations tick (coven#816).
//!
//! The daemon reconciles terminal session evidence before planning, recovering,
//! claiming, and dispatching occurrences on a 60-second cadence.

#[cfg(test)]
use crate::timestamp::Rfc3339;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};

const SCHEDULER_INTERVAL: Duration = Duration::from_secs(60);
#[cfg(test)]
// This is only a hang guard; shutdown promptness is proven by wake-signal tests.
const SCHEDULER_SHUTDOWN_JOIN_BUDGET: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct MonotonicInstant(Duration);

impl MonotonicInstant {
    #[cfg(test)]
    const ZERO: Self = Self(Duration::ZERO);

    fn saturating_add(self, duration: Duration) -> Self {
        Self(self.0.saturating_add(duration))
    }

    fn saturating_duration_since(self, earlier: Self) -> Duration {
        self.0.saturating_sub(earlier.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WakeReason {
    Deadline,
    Signaled,
    Shutdown,
}

pub(crate) trait AutomationClock: Send + Sync {
    #[cfg(test)]
    fn scheduler_phase(&self, _phase: &'static str) {}

    fn now_utc(&self) -> chrono::DateTime<chrono::Utc>;
    fn monotonic_now(&self) -> MonotonicInstant;
    fn sleep_until_or_wake(
        &self,
        deadline: MonotonicInstant,
        wake: &AutomationWakeSignal,
        observed_generation: u64,
    ) -> WakeReason;
}

pub(crate) struct SystemAutomationClock {
    monotonic_origin: Instant,
    wait_observer: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for SystemAutomationClock {
    fn default() -> Self {
        Self {
            monotonic_origin: Instant::now(),
            wait_observer: None,
        }
    }
}

impl SystemAutomationClock {
    pub(crate) fn with_wait_observer(observer: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            monotonic_origin: Instant::now(),
            wait_observer: Some(observer),
        }
    }
}

impl AutomationClock for SystemAutomationClock {
    fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now()
    }

    fn monotonic_now(&self) -> MonotonicInstant {
        MonotonicInstant(self.monotonic_origin.elapsed())
    }

    fn sleep_until_or_wake(
        &self,
        deadline: MonotonicInstant,
        wake: &AutomationWakeSignal,
        observed_generation: u64,
    ) -> WakeReason {
        let mut state = wake
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if state.shutdown {
                return WakeReason::Shutdown;
            }
            if state.generation != observed_generation {
                return WakeReason::Signaled;
            }
            let remaining = deadline.saturating_duration_since(self.monotonic_now());
            if remaining.is_zero() {
                return WakeReason::Deadline;
            }
            if let Some(observer) = &self.wait_observer {
                observer();
            }
            let waited = wake
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = waited.0;
        }
    }
}

#[derive(Debug, Default)]
struct AutomationWakeState {
    generation: u64,
    shutdown: bool,
}

#[derive(Debug, Default)]
pub(crate) struct AutomationWakeSignal {
    state: Mutex<AutomationWakeState>,
    changed: Condvar,
}

impl AutomationWakeSignal {
    fn generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .generation
    }

    fn wake(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.generation = state.generation.wrapping_add(1);
        self.changed.notify_all();
    }

    fn is_shutdown(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .shutdown
    }

    fn shutdown(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.shutdown = true;
        self.changed.notify_all();
    }
}

static SCHEDULER_WAKES: OnceLock<Mutex<HashMap<PathBuf, Weak<AutomationWakeSignal>>>> =
    OnceLock::new();

fn scheduler_wakes() -> &'static Mutex<HashMap<PathBuf, Weak<AutomationWakeSignal>>> {
    SCHEDULER_WAKES.get_or_init(|| Mutex::new(HashMap::new()))
}

struct SchedulerWakeRegistration {
    home: PathBuf,
    wake: Weak<AutomationWakeSignal>,
}

impl Drop for SchedulerWakeRegistration {
    fn drop(&mut self) {
        let mut registrations = scheduler_wakes()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if registrations
            .get(&self.home)
            .is_some_and(|registered| Weak::ptr_eq(registered, &self.wake))
        {
            registrations.remove(&self.home);
        }
    }
}

fn register_scheduler_wake(
    coven_home: &Path,
    wake: Weak<AutomationWakeSignal>,
) -> Result<SchedulerWakeRegistration> {
    let home = coven_home.to_path_buf();
    let mut registrations = scheduler_wakes()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if registrations.get(&home).and_then(Weak::upgrade).is_some() {
        anyhow::bail!(
            "automations scheduler is already registered for {}",
            home.display()
        );
    }
    registrations.insert(home.clone(), wake.clone());
    Ok(SchedulerWakeRegistration { home, wake })
}

pub(crate) fn wake_automations_scheduler(coven_home: &Path) -> bool {
    let wake = scheduler_wakes()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(coven_home)
        .and_then(Weak::upgrade);
    if let Some(wake) = wake {
        wake.wake();
        true
    } else {
        false
    }
}

/// One automations pass: open the store, run the full tick (plan, recover,
/// claim), then dispatch every claimed occurrence through the shared
/// session-launch runtime. Failures land in the daemon recovery log via the
/// caller.
#[cfg(test)]
fn process_automations_tick(
    coven_home: &Path,
    runtime: &dyn crate::api::SessionRuntime,
) -> Result<super::occurrences::TickReport> {
    process_automations_pass(
        coven_home,
        runtime,
        &SystemAutomationClock::default(),
        &AutomationWakeSignal::default(),
        None,
    )
}

#[cfg(test)]
fn process_automations_pass(
    coven_home: &Path,
    runtime: &dyn crate::api::SessionRuntime,
    clock: &dyn AutomationClock,
    wake: &AutomationWakeSignal,
    startup_cutoff: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<super::occurrences::TickReport> {
    process_automations_pass_inner(coven_home, runtime, clock, wake, startup_cutoff, None)
        .map(|report| report.tick)
        .map_err(|failure| failure.error)
}

pub(super) fn process_automations_pass_with_scheduler(
    coven_home: &Path,
    runtime: &dyn crate::api::SessionRuntime,
    clock: &dyn AutomationClock,
    wake: &AutomationWakeSignal,
    startup_cutoff: Option<chrono::DateTime<chrono::Utc>>,
    fence: &super::leadership::SchedulerFence,
    pass: SchedulerPassContext<'_>,
) -> Result<super::occurrences::TickReport> {
    let started_at = clock.now_utc();
    let started_monotonic = clock.monotonic_now();
    let result = process_automations_pass_inner(
        coven_home,
        runtime,
        clock,
        wake,
        startup_cutoff,
        Some(fence),
    );
    let finished_at = clock.now_utc();
    let duration_ms = i64::try_from(
        clock
            .monotonic_now()
            .saturating_duration_since(started_monotonic)
            .as_millis(),
    )
    .context("automations scheduler pass duration exceeds supported range")?;
    let store_path = crate::api::store_path(coven_home);
    #[cfg(test)]
    clock.scheduler_phase("diagnostics-store-opening");
    let conn = crate::store::open_store(&store_path)?;
    #[cfg(test)]
    clock.scheduler_phase("diagnostics-store-open");
    match result {
        Ok(report) => {
            let record = super::diagnostics::SchedulerPassRecord {
                trigger: pass.trigger,
                scheduled_at: pass.scheduled_at,
                started_at,
                finished_at,
                duration_ms,
                status: "succeeded",
                error_class: None,
                planned: Some(report.tick.planned.len()),
                recovered: Some(report.tick.recovered),
                claimed: Some(report.tick.claimed.len()),
                dispatched: Some(report.dispatch.dispatched.len()),
                failures: Some(report.tick.failed.len() + report.dispatch.failed.len()),
            };
            super::diagnostics::record_scheduler_pass(&conn, fence, &record)?;
            Ok(report.tick)
        }
        Err(failure) => {
            let planned = failure.tick.as_ref().map(|tick| tick.planned.len());
            let recovered = failure.tick.as_ref().map(|tick| tick.recovered);
            let claimed = failure.tick.as_ref().map(|tick| tick.claimed.len());
            let failures = failure
                .tick
                .as_ref()
                .map(|tick| tick.failed.len().saturating_add(1));
            let record = super::diagnostics::SchedulerPassRecord {
                trigger: pass.trigger,
                scheduled_at: pass.scheduled_at,
                started_at,
                finished_at,
                duration_ms,
                status: "failed",
                error_class: Some("scheduler_pass_failed"),
                planned,
                recovered,
                claimed,
                dispatched: None,
                failures,
            };
            super::diagnostics::record_scheduler_pass(&conn, fence, &record).with_context(
                || {
                    format!(
                        "failed to record automations scheduler pass after: {:#}",
                        failure.error
                    )
                },
            )?;
            Err(failure.error)
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct SchedulerPassContext<'a> {
    pub(super) trigger: &'a str,
    pub(super) scheduled_at: DateTime<Utc>,
}

struct CompletedAutomationPass {
    tick: super::occurrences::TickReport,
    dispatch: super::runner::DispatchReport,
}

struct FailedAutomationPass {
    tick: Option<super::occurrences::TickReport>,
    error: anyhow::Error,
}

fn process_automations_pass_inner(
    coven_home: &Path,
    runtime: &dyn crate::api::SessionRuntime,
    clock: &dyn AutomationClock,
    wake: &AutomationWakeSignal,
    startup_cutoff: Option<chrono::DateTime<chrono::Utc>>,
    scheduler_fence: Option<&super::leadership::SchedulerFence>,
) -> std::result::Result<CompletedAutomationPass, FailedAutomationPass> {
    let store_path = crate::api::store_path(coven_home);
    #[cfg(test)]
    clock.scheduler_phase("pass-store-opening");
    let conn = crate::store::open_store(&store_path)
        .map_err(|error| FailedAutomationPass { tick: None, error })?;
    #[cfg(test)]
    clock.scheduler_phase("pass-store-open");
    let now = clock.now_utc();
    if let Some(fence) = scheduler_fence {
        let current = fence
            .is_current(&conn)
            .map_err(|error| FailedAutomationPass { tick: None, error })?;
        if !current {
            return Err(FailedAutomationPass {
                tick: None,
                error: anyhow::anyhow!("automations scheduler fence is stale"),
            });
        }
    }
    reconcile_automation_runs(coven_home, &conn, runtime, now, startup_cutoff)
        .map_err(|error| FailedAutomationPass { tick: None, error })?;
    let report = match scheduler_fence {
        Some(fence) => super::occurrences::tick_with_scheduler_fence(&conn, now, fence),
        None => super::occurrences::tick(&conn, now),
    }
    .map_err(|error| FailedAutomationPass { tick: None, error })?;
    let dispatch = match scheduler_fence {
        Some(fence) => {
            super::runner::dispatch_claimed_occurrences_with_clock_and_cancel_and_scheduler(
                &conn,
                runtime,
                now,
                || clock.now_utc(),
                || wake.is_shutdown(),
                fence,
            )
        }
        None => super::runner::dispatch_claimed_occurrences_with_clock_and_cancel(
            &conn,
            runtime,
            now,
            || clock.now_utc(),
            || wake.is_shutdown(),
        ),
    };
    let dispatch = dispatch.map_err(|error| FailedAutomationPass {
        tick: Some(report.clone()),
        error: anyhow::Error::msg(error),
    })?;
    Ok(CompletedAutomationPass {
        tick: report,
        dispatch,
    })
}

pub(super) fn reconcile_automation_runs(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    runtime: &dyn crate::api::SessionRuntime,
    now: chrono::DateTime<chrono::Utc>,
    startup_cutoff: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<()> {
    if let Some(startup_cutoff) = startup_cutoff {
        super::runner::fail_unlaunched_manual_claims(conn, now, startup_cutoff)
            .map_err(anyhow::Error::msg)?;
    }
    super::runner::recover_restart_containment(coven_home, conn, now, startup_cutoff)
        .map_err(anyhow::Error::msg)?;
    super::cancellation::reconcile_expired_cancellations(conn, runtime, now)
        .map_err(anyhow::Error::msg)?;
    // A mission whose familiar revision was revoked while it runs is stopped
    // behind its run's stop fence (#1313, M-12).
    for failure in
        super::missions::stop_withdrawn_missions(conn, runtime, now).map_err(anyhow::Error::msg)?
    {
        crate::daemon::append_daemon_recovery_log(coven_home, &failure);
    }
    for failure in
        super::runner::recover_abandoned_launches(conn, runtime, now).map_err(anyhow::Error::msg)?
    {
        crate::daemon::append_daemon_recovery_log(coven_home, &failure);
    }
    for failure in
        super::runner::enforce_run_timeouts(conn, runtime, now).map_err(anyhow::Error::msg)?
    {
        crate::daemon::append_daemon_recovery_log(coven_home, &failure);
    }
    let settlement = super::runner::settle_finished_runs(conn, now).map_err(anyhow::Error::msg)?;
    for skipped in &settlement.skipped {
        crate::daemon::append_daemon_recovery_log(
            coven_home,
            &format!("automation settlement skipped: {skipped}"),
        );
    }
    // Settlement committed each run's delivery obligation with its terminal
    // status; discharge them into the main-session inbox (coven#1179). An
    // error leaves the obligations pending for the next tick.
    match super::delivery::deliver_pending_results(coven_home, conn, Some(runtime), now) {
        Ok(delivery) => {
            for (run_id, reason) in &delivery.failed {
                crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!("automation run `{run_id}` result was not delivered: {reason}"),
                );
            }
            for warning in &delivery.warnings {
                crate::daemon::append_daemon_recovery_log(coven_home, warning);
            }
        }
        Err(error) => crate::daemon::append_daemon_recovery_log(
            coven_home,
            &format!("automation result delivery deferred: {error:#}"),
        ),
    }
    // Compact Home once its reported fill crosses the threshold, and settle
    // compactions already requested (coven#1181).
    match crate::main_session_compaction::tick(coven_home, runtime, now) {
        Ok(compaction) => {
            for (id, reason) in &compaction.failed {
                crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!("main-session compaction `{id}` failed: {reason}"),
                );
            }
        }
        Err(error) => crate::daemon::append_daemon_recovery_log(
            coven_home,
            &format!("main-session compaction deferred: {error:#}"),
        ),
    }
    super::runner::cleanup_terminal_containment_receipts(coven_home, conn)
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

pub struct AutomationSchedulerHandle {
    wake: Arc<AutomationWakeSignal>,
    thread: Option<JoinHandle<()>>,
}

impl AutomationSchedulerHandle {
    pub fn request_shutdown(&self) {
        self.wake.shutdown();
    }

    pub fn finish_shutdown(mut self, deadline: Instant) -> Result<()> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        while !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if thread.is_finished() {
            thread.join().map_err(|_| {
                anyhow::anyhow!("automations scheduler thread panicked during shutdown")
            })
        } else {
            eprintln!(
                "coven daemon: automations scheduler did not stop within the shared shutdown window; detaching for process exit"
            );
            Ok(())
        }
    }

    #[cfg(test)]
    fn shutdown(self) -> Result<()> {
        let deadline = Instant::now() + SCHEDULER_SHUTDOWN_JOIN_BUDGET;
        self.request_shutdown();
        self.finish_shutdown(deadline)
    }

    pub(crate) fn shutdown_and_join_until(&mut self, deadline: Instant) -> Result<()> {
        self.request_shutdown();
        let Some(thread) = self.thread.as_ref() else {
            return Ok(());
        };
        while !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if !thread.is_finished() {
            anyhow::bail!("automations scheduler did not stop before the conformance deadline");
        }
        let thread = self.thread.take().expect("scheduler thread is present");
        thread
            .join()
            .map_err(|_| anyhow::anyhow!("automations scheduler thread panicked during shutdown"))
    }
}

impl Drop for AutomationSchedulerHandle {
    fn drop(&mut self) {
        self.wake.shutdown();
    }
}

#[cfg(test)]
fn run_automations_scheduler(
    coven_home: &Path,
    runtime: &dyn crate::api::SessionRuntime,
    clock: &dyn AutomationClock,
    wake: &AutomationWakeSignal,
) -> Result<()> {
    let conn = crate::store::open_store(&crate::api::store_path(coven_home))?;
    let mut leadership =
        super::leadership::SchedulerLeadership::acquire(coven_home, &conn, clock.now_utc())?;
    let observed_generation = wake.generation();
    let startup_cutoff = clock.now_utc();
    process_automations_pass_with_scheduler(
        coven_home,
        runtime,
        clock,
        wake,
        Some(startup_cutoff),
        &leadership.fence(),
        SchedulerPassContext {
            trigger: "startup",
            scheduled_at: startup_cutoff,
        },
    )?;
    run_automations_scheduler_after_startup(
        coven_home,
        runtime,
        clock,
        wake,
        observed_generation,
        &leadership.fence(),
    );
    record_shutdown_reconciliation(coven_home, clock.now_utc());
    leadership.release(&conn)?;
    Ok(())
}

fn record_shutdown_reconciliation(coven_home: &Path, now: DateTime<Utc>) {
    let result = crate::store::open_store(&crate::api::store_path(coven_home)).and_then(|conn| {
        super::runner::mark_active_attempts_for_restart_reconciliation(&conn, now)
            .map(|_| ())
            .map_err(anyhow::Error::msg)
    });
    if let Err(error) = result {
        crate::daemon::append_daemon_recovery_log(
            coven_home,
            &format!("automations shutdown reconciliation failed: {error:#}"),
        );
    }
}

fn run_automations_scheduler_after_startup(
    coven_home: &Path,
    runtime: &dyn crate::api::SessionRuntime,
    clock: &dyn AutomationClock,
    wake: &AutomationWakeSignal,
    mut observed_generation: u64,
    fence: &super::leadership::SchedulerFence,
) {
    loop {
        let scheduled_at = clock.now_utc()
            + chrono::Duration::from_std(SCHEDULER_INTERVAL)
                .expect("scheduler interval must fit chrono duration");
        let deadline = clock.monotonic_now().saturating_add(SCHEDULER_INTERVAL);
        let wake_reason = clock.sleep_until_or_wake(deadline, wake, observed_generation);
        match wake_reason {
            WakeReason::Shutdown => return,
            WakeReason::Deadline | WakeReason::Signaled => {
                observed_generation = wake.generation();
            }
        }
        let (trigger, scheduled_at) = match wake_reason {
            WakeReason::Deadline => ("deadline", scheduled_at),
            WakeReason::Signaled => ("wake", clock.now_utc()),
            WakeReason::Shutdown => unreachable!("shutdown returned above"),
        };
        if let Err(error) = process_automations_pass_with_scheduler(
            coven_home,
            runtime,
            clock,
            wake,
            None,
            fence,
            SchedulerPassContext {
                trigger,
                scheduled_at,
            },
        ) {
            crate::daemon::append_daemon_recovery_log(
                coven_home,
                &format!("automations tick failed: {error:#}"),
            );
        }
    }
}

/// The recovery a scheduler runs once it holds leadership, before its startup
/// pass: pre-ownership launches whose receipt proves no process started, then
/// daemon claims that never launched.
pub(super) fn recover_before_startup_pass(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    now: DateTime<Utc>,
) -> Result<()> {
    super::runner::recover_no_process_preownership_launches(coven_home, conn, now)
        .map_err(anyhow::Error::msg)?;
    super::runner::restore_unlaunched_daemon_claims_for_retry(conn, now)
        .map_err(anyhow::Error::msg)?;
    Ok(())
}

/// Starts the automations scheduler. The worker immediately performs startup
/// reconciliation and due-work dispatch without delaying transport readiness.
/// The returned handle wakes and joins the worker on daemon shutdown.
pub fn start_automations_scheduler(
    coven_home: &Path,
    runtime: Arc<dyn crate::api::SessionRuntime + Send + Sync>,
) -> Result<AutomationSchedulerHandle> {
    start_automations_scheduler_with_clock(
        coven_home,
        runtime,
        Arc::new(SystemAutomationClock::default()),
    )
}

pub(crate) fn start_automations_scheduler_with_clock(
    coven_home: &Path,
    runtime: Arc<dyn crate::api::SessionRuntime + Send + Sync>,
    clock: Arc<dyn AutomationClock>,
) -> Result<AutomationSchedulerHandle> {
    let wake = Arc::new(AutomationWakeSignal::default());
    let registration = register_scheduler_wake(coven_home, Arc::downgrade(&wake))?;

    let store_path = crate::api::store_path(coven_home);
    #[cfg(test)]
    clock.scheduler_phase("startup-store-opening");
    let conn = crate::store::open_store(&store_path)?;
    #[cfg(test)]
    clock.scheduler_phase("startup-store-open");
    let recovery_now = clock.now_utc();
    let leadership =
        super::leadership::SchedulerLeadership::acquire(coven_home, &conn, recovery_now)?;
    recover_before_startup_pass(coven_home, &conn, recovery_now)?;
    drop(conn);

    let observed_generation = wake.generation();

    let home = coven_home.to_path_buf();
    let thread_wake = Arc::clone(&wake);
    let thread = std::thread::Builder::new()
        .name("coven-automations-scheduler".into())
        .spawn(move || {
            #[cfg(test)]
            clock.scheduler_phase("scheduler-thread-started");
            let _registration = registration;
            let mut leadership = leadership;
            let fence = leadership.fence();
            if let Err(error) = process_automations_pass_with_scheduler(
                &home,
                runtime.as_ref(),
                clock.as_ref(),
                thread_wake.as_ref(),
                Some(recovery_now),
                &fence,
                SchedulerPassContext {
                    trigger: "startup",
                    scheduled_at: recovery_now,
                },
            ) {
                crate::daemon::append_daemon_recovery_log(
                    &home,
                    &format!("automations startup tick failed: {error:#}"),
                );
            }
            #[cfg(test)]
            clock.scheduler_phase("first-pass-finished");
            if !thread_wake.is_shutdown() {
                run_automations_scheduler_after_startup(
                    &home,
                    runtime.as_ref(),
                    clock.as_ref(),
                    thread_wake.as_ref(),
                    observed_generation,
                    &fence,
                );
            }
            record_shutdown_reconciliation(&home, clock.now_utc());
            match crate::store::open_store(&crate::api::store_path(&home))
                .and_then(|conn| leadership.release(&conn).map(|_| ()))
            {
                Ok(()) => {}
                Err(error) => crate::daemon::append_daemon_recovery_log(
                    &home,
                    &format!("automations scheduler authority release failed: {error:#}"),
                ),
            }
        })
        .context("failed to spawn automations scheduler")?;
    Ok(AutomationSchedulerHandle {
        wake,
        thread: Some(thread),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automations::definition::RoutineDefinition;
    use crate::automations::store::insert_definition;
    use chrono::{TimeZone, Utc};
    use serde_json::json;
    use std::collections::{BTreeSet, VecDeque};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
    use std::sync::{Arc, Mutex};

    struct FailingDispatchClock {
        now: chrono::DateTime<Utc>,
        store_path: std::path::PathBuf,
        calls: AtomicUsize,
    }

    impl AutomationClock for FailingDispatchClock {
        fn now_utc(&self) -> chrono::DateTime<Utc> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 3 {
                let conn = crate::store::open_store(&self.store_path).unwrap();
                conn.execute_batch("DROP TABLE automation_occurrences")
                    .unwrap();
            }
            self.now
        }

        fn monotonic_now(&self) -> MonotonicInstant {
            MonotonicInstant::ZERO
        }

        fn sleep_until_or_wake(
            &self,
            _deadline: MonotonicInstant,
            _wake: &AutomationWakeSignal,
            _observed_generation: u64,
        ) -> WakeReason {
            unreachable!("the failing dispatch clock does not sleep")
        }
    }

    #[test]
    fn failed_pass_status_preserves_completed_tick_metrics() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let store_path = home.join("coven.sqlite3");
        crate::store::initialize_store(&store_path).unwrap();
        let conn = crate::store::open_store(&store_path).unwrap();
        insert_definition(&conn, &definition("partial-pass")).unwrap();
        set_created_at(&conn, "partial-pass", "2026-08-31T08:00:00.000Z");
        let now = Utc.with_ymd_and_hms(2026, 9, 1, 10, 0, 0).unwrap();
        let leadership =
            super::super::leadership::SchedulerLeadership::acquire(home, &conn, now).unwrap();
        let clock = FailingDispatchClock {
            now,
            store_path: store_path.clone(),
            calls: AtomicUsize::new(0),
        };

        let error = process_automations_pass_with_scheduler(
            home,
            &crate::api::NoopSessionRuntime,
            &clock,
            &AutomationWakeSignal::default(),
            None,
            &leadership.fence(),
            SchedulerPassContext {
                trigger: "startup",
                scheduled_at: now,
            },
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("automation_occurrences"));
        let (status, planned, claimed, failures): (String, i64, i64, i64) = conn
            .query_row(
                "SELECT status, planned, claimed, failures
                 FROM automation_scheduler_last_pass
                 WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "failed");
        assert_eq!(planned, 1);
        assert_eq!(claimed, 1);
        assert_eq!(failures, 1);
    }

    #[test]
    fn scheduler_start_pins_its_generation_on_scheduled_work() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        insert_definition(&conn, &definition("generation-pinned")).unwrap();
        set_created_at(&conn, "generation-pinned", "2020-01-01T08:00:00.000Z");
        // Keep this observer initialized while the scheduler finishes dispatch.
        // The runtime signal precedes pass completion: reopening here can race
        // the scheduler's last-connection WAL cleanup, unrelated to pinning.
        let (started_tx, started_rx) = sync_channel(1);

        let handle = start_automations_scheduler(
            home,
            Arc::new(NotifyingRunningRuntime {
                started: started_tx,
            }),
        )
        .unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("startup pass should publish runtime ownership");

        let (occurrence_generation, authority_generation): (i64, i64) = conn
            .query_row(
                "SELECT o.scheduler_generation, authority.generation
                 FROM automation_occurrences AS o
                 CROSS JOIN automation_scheduler_authority AS authority
                 WHERE o.automation_id = 'generation-pinned'
                   AND authority.id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();

        assert_eq!(occurrence_generation, authority_generation);
        assert!(occurrence_generation >= 1);
        handle.shutdown().unwrap();
    }

    #[test]
    fn direct_scheduler_runner_refuses_a_second_home_owner() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
        let handle =
            start_automations_scheduler(home, Arc::new(crate::api::NoopSessionRuntime)).unwrap();
        let clock = FixedSystemClock {
            now: Utc.with_ymd_and_hms(2026, 9, 1, 12, 0, 0).unwrap(),
            system: SystemAutomationClock::default(),
        };
        let wake = AutomationWakeSignal::default();
        wake.shutdown();

        let error = run_automations_scheduler(home, &crate::api::NoopSessionRuntime, &clock, &wake)
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("automations scheduler leadership is already held"),
            "{error:#}"
        );
        handle.shutdown().unwrap();
    }

    fn definition(id: &str) -> RoutineDefinition {
        RoutineDefinition::from_json(&json!({
            "schemaVersion": 1,
            "id": id,
            "name": id,
            "status": "ACTIVE",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "utc",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "cwd": "/work/project",
            "prompt": "Do the thing."
        }))
        .unwrap()
    }

    #[test]
    fn tick_plans_and_claims_against_the_daemon_store() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        insert_definition(&conn, &definition("daily")).unwrap();
        // Backdate creation so the 09:00 slot is due at any tick hour.
        let old_created = (chrono::Utc::now() - chrono::Duration::days(1)).millis_z();
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = ?1, updated_at = ?1
             WHERE id = 'daily'",
            rusqlite::params![old_created],
        )
        .unwrap();
        drop(conn);

        let report = process_automations_tick(home, &crate::api::NoopSessionRuntime).unwrap();
        assert_eq!(report.planned.len(), 1);
        assert_eq!(report.claimed.len(), 1);

        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE automation_id = 'daily'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // A launch acknowledgement proves only that the runtime accepted the
        // session. Terminal settlement waits for completion evidence.
        assert_eq!(state, "running");
        let runs = super::super::runs::list_runs(&conn, "daily", 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "running");
        assert!(runs[0].session_id.is_some());
        assert_eq!(runs[0].finished_at, None);
    }

    #[test]
    fn tick_dispatches_a_preexisting_daemon_claim_without_new_claims() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        let routine = definition("preclaimed");
        insert_definition(&conn, &routine).unwrap();
        let now = chrono::Utc::now();
        assert!(super::super::occurrences::insert_claimed_occurrence(
            &conn,
            "preexisting-daemon-claim",
            &routine.id,
            "daemon",
            60,
            now,
        )
        .unwrap());
        drop(conn);

        let report = process_automations_tick(home, &crate::api::NoopSessionRuntime).unwrap();
        assert!(report.claimed.is_empty());

        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = 'preexisting-daemon-claim'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "running");
        assert_eq!(
            super::super::runs::list_runs(&conn, &routine.id, 10)
                .unwrap()
                .len(),
            1
        );
    }

    struct ScriptedClock {
        state: Mutex<ScriptedClockState>,
    }

    struct ScriptedClockState {
        now: chrono::DateTime<Utc>,
        monotonic: MonotonicInstant,
        waits: VecDeque<(chrono::Duration, Duration, WakeReason)>,
    }

    impl ScriptedClock {
        fn new(
            now: chrono::DateTime<Utc>,
            waits: impl IntoIterator<Item = (chrono::Duration, Duration, WakeReason)>,
        ) -> Self {
            Self {
                state: Mutex::new(ScriptedClockState {
                    now,
                    monotonic: MonotonicInstant::ZERO,
                    waits: waits.into_iter().collect(),
                }),
            }
        }
    }

    impl AutomationClock for ScriptedClock {
        fn now_utc(&self) -> chrono::DateTime<Utc> {
            self.state.lock().unwrap().now
        }

        fn monotonic_now(&self) -> MonotonicInstant {
            self.state.lock().unwrap().monotonic
        }

        fn sleep_until_or_wake(
            &self,
            _deadline: MonotonicInstant,
            _wake: &AutomationWakeSignal,
            _observed_generation: u64,
        ) -> WakeReason {
            let mut state = self.state.lock().unwrap();
            let (wall_advance, monotonic_advance, reason) =
                state.waits.pop_front().expect("scripted wait");
            state.now += wall_advance;
            state.monotonic = state.monotonic.saturating_add(monotonic_advance);
            reason
        }
    }

    struct FixedSystemClock {
        now: chrono::DateTime<Utc>,
        system: SystemAutomationClock,
    }

    impl AutomationClock for FixedSystemClock {
        fn now_utc(&self) -> chrono::DateTime<Utc> {
            self.now
        }

        fn monotonic_now(&self) -> MonotonicInstant {
            self.system.monotonic_now()
        }

        fn sleep_until_or_wake(
            &self,
            deadline: MonotonicInstant,
            wake: &AutomationWakeSignal,
            observed_generation: u64,
        ) -> WakeReason {
            self.system
                .sleep_until_or_wake(deadline, wake, observed_generation)
        }
    }

    struct ControlledShutdownClock {
        now: chrono::DateTime<Utc>,
        phases: std::sync::mpsc::Sender<(&'static str, Instant)>,
        release: Mutex<Receiver<()>>,
    }

    impl AutomationClock for ControlledShutdownClock {
        fn scheduler_phase(&self, phase: &'static str) {
            let _ = self.phases.send((phase, Instant::now()));
        }

        fn now_utc(&self) -> chrono::DateTime<Utc> {
            self.now
        }

        fn monotonic_now(&self) -> MonotonicInstant {
            MonotonicInstant::ZERO
        }

        fn sleep_until_or_wake(
            &self,
            _deadline: MonotonicInstant,
            _wake: &AutomationWakeSignal,
            _observed_generation: u64,
        ) -> WakeReason {
            self.scheduler_phase("clock-wait");
            let _ = self.release.lock().unwrap().recv();
            WakeReason::Shutdown
        }
    }

    fn wait_for_controlled_clock(
        phases: Receiver<(&'static str, Instant)>,
        started: Instant,
        guard: Duration,
    ) -> Result<()> {
        let deadline = Instant::now() + guard;
        let mut observed = Vec::new();
        loop {
            match phases.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(("clock-wait", _)) => return Ok(()),
                Ok((phase, at)) => observed.push((phase, at.duration_since(started))),
                Err(error) => {
                    let reason = match error {
                        std::sync::mpsc::RecvTimeoutError::Disconnected => {
                            "scheduler exited before clock wait"
                        }
                        std::sync::mpsc::RecvTimeoutError::Timeout => {
                            "scheduler readiness guard expired"
                        }
                    };
                    anyhow::bail!(
                        "{reason} after {:?}; phases: {observed:?}",
                        started.elapsed()
                    );
                }
            }
        }
    }

    #[test]
    fn controlled_clock_reports_early_exit_and_stalled_phase_separately() {
        for exited in [true, false] {
            let started = Instant::now();
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(("pass-store-opening", Instant::now())).unwrap();
            if exited {
                drop(tx);
            }
            // A zero guard deterministically inspects the already queued phase.
            let message = wait_for_controlled_clock(rx, started, Duration::ZERO)
                .unwrap_err()
                .to_string();
            let expected = if exited {
                "scheduler exited"
            } else {
                "guard expired"
            };
            assert!(
                message.contains(expected) && message.contains("pass-store-opening"),
                "{message}"
            );
        }
    }

    #[test]
    fn strict_scheduler_shutdown_reports_a_join_deadline() {
        let temp = tempfile::tempdir().unwrap();
        crate::daemon::ensure_private_coven_home(temp.path()).unwrap();
        let started = Instant::now();
        let (phases, observed) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = sync_channel(1);
        let clock = Arc::new(ControlledShutdownClock {
            now: Utc.with_ymd_and_hms(2026, 9, 1, 10, 0, 0).unwrap(),
            phases,
            release: Mutex::new(release_rx),
        });
        let mut handle = start_automations_scheduler_with_clock(
            temp.path(),
            Arc::new(crate::api::NoopSessionRuntime),
            clock,
        )
        .unwrap();
        // Initialization includes a real store and first pass. Only guard against
        // a wedged worker here; the blocked join below is the deadline under test.
        wait_for_controlled_clock(observed, started, Duration::from_secs(60)).unwrap();

        let error = handle
            .shutdown_and_join_until(Instant::now() + Duration::from_millis(25))
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("did not stop before the conformance deadline"));
        release_tx.send(()).unwrap();
        handle
            .shutdown_and_join_until(Instant::now() + Duration::from_secs(5))
            .unwrap();
    }

    struct BlockingFirstLaunchRuntime {
        launches: AtomicUsize,
        first_started: SyncSender<()>,
        first_release: Mutex<Receiver<()>>,
        second_started: SyncSender<()>,
    }

    impl crate::api::SessionRuntime for BlockingFirstLaunchRuntime {
        fn launch_session(&self, _launch: &crate::api::SessionLaunch) -> Result<()> {
            anyhow::bail!("blocking runtime requires the contained adopted launch path")
        }

        fn launch_contained_adopted_session(
            &self,
            _launch: &crate::api::SessionLaunch,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            ownership_established: &mut dyn FnMut() -> Result<()>,
        ) -> Result<()> {
            ownership_established()?;
            match self.launches.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    self.first_started
                        .send(())
                        .context("failed to report first scheduler launch")?;
                    self.first_release
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .recv()
                        .context("failed to release first scheduler launch")?;
                }
                1 => {
                    self.second_started
                        .send(())
                        .context("failed to report second scheduler launch")?;
                }
                _ => {}
            }
            Ok(())
        }

        fn send_input(&self, _session_id: &str, _payload: &serde_json::Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }
    }

    struct BlockingRejectedLaunchRuntime {
        started: SyncSender<()>,
        release: Mutex<Receiver<()>>,
    }

    impl crate::api::SessionRuntime for BlockingRejectedLaunchRuntime {
        fn launch_session(&self, _launch: &crate::api::SessionLaunch) -> Result<()> {
            anyhow::bail!("blocking runtime requires the contained adopted launch path")
        }

        fn launch_contained_adopted_session(
            &self,
            _launch: &crate::api::SessionLaunch,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            _ownership_established: &mut dyn FnMut() -> Result<()>,
        ) -> Result<()> {
            self.started
                .send(())
                .context("failed to report blocked scheduler launch")?;
            self.release
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .recv()
                .context("failed to release blocked scheduler launch")?;
            Err(anyhow::Error::new(
                crate::api::RuntimeLaunchAdmissionClosedError,
            ))
        }

        fn send_input(&self, _session_id: &str, _payload: &serde_json::Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }
    }

    struct NotifyingRunningRuntime {
        started: SyncSender<String>,
    }

    impl crate::api::SessionRuntime for NotifyingRunningRuntime {
        fn launch_session(&self, _launch: &crate::api::SessionLaunch) -> Result<()> {
            unreachable!("automation dispatch uses the contained adopted launch path")
        }

        fn launch_contained_adopted_session(
            &self,
            launch: &crate::api::SessionLaunch,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            ownership_established: &mut dyn FnMut() -> Result<()>,
        ) -> Result<()> {
            ownership_established()?;
            self.started
                .send(launch.id.clone())
                .context("failed to report running automation launch")
        }

        fn send_input(&self, _session_id: &str, _payload: &serde_json::Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }
    }

    fn set_created_at(conn: &rusqlite::Connection, id: &str, created_at: &str) {
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = ?2, updated_at = ?2
             WHERE id = ?1",
            rusqlite::params![id, created_at],
        )
        .unwrap();
    }

    #[test]
    fn scheduler_runs_a_full_due_pass_before_its_first_wait() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        insert_definition(&conn, &definition("startup-due")).unwrap();
        set_created_at(&conn, "startup-due", "2026-08-29T08:00:00.000Z");
        drop(conn);

        let clock = ScriptedClock::new(
            Utc.with_ymd_and_hms(2026, 8, 30, 10, 0, 0).unwrap(),
            [(
                chrono::Duration::zero(),
                Duration::ZERO,
                WakeReason::Shutdown,
            )],
        );
        let wake = Arc::new(AutomationWakeSignal::default());

        run_automations_scheduler(home, &crate::api::NoopSessionRuntime, &clock, wake.as_ref())
            .unwrap();

        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE automation_id = 'startup-due'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            state, "recovery_required",
            "shutdown must preserve the launched work for restart reconciliation"
        );
    }

    #[test]
    fn startup_settles_terminal_run_before_planning_and_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        let routine = definition("startup-order");
        insert_definition(&conn, &routine).unwrap();
        let previous_started = Utc::now();
        let created_at = (previous_started - chrono::Duration::days(2)).millis_z();
        set_created_at(&conn, "startup-order", &created_at);
        let previous = super::super::runner::run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            previous_started,
        )
        .unwrap();
        let previous_finished = previous_started + chrono::Duration::seconds(1);
        crate::store::update_session_terminal_if_active(
            &conn,
            previous.session_id.as_deref().unwrap(),
            "completed",
            Some(0),
            &previous_finished.millis_z(),
        )
        .unwrap();
        drop(conn);

        let clock = FixedSystemClock {
            now: previous_started + chrono::Duration::days(1),
            system: SystemAutomationClock::default(),
        };
        let wake = AutomationWakeSignal::default();
        process_automations_pass(
            home,
            &crate::api::NoopSessionRuntime,
            &clock,
            &wake,
            Some(clock.now),
        )
        .unwrap();
        process_automations_pass(
            home,
            &crate::api::NoopSessionRuntime,
            &clock,
            &wake,
            Some(clock.now),
        )
        .unwrap();

        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        let runs = super::super::runs::list_runs(&conn, &routine.id, 10).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(
            runs.iter().filter(|run| run.status == "succeeded").count(),
            1
        );
        assert_eq!(runs.iter().filter(|run| run.status == "running").count(), 1);
        let scheduled_occurrences: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_occurrences
                 WHERE automation_id = ?1 AND kind = 'scheduled'",
                [&routine.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(scheduled_occurrences, 1);
    }

    #[test]
    fn scheduler_wake_replans_without_waiting_for_the_periodic_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        insert_definition(&conn, &definition("wake-due")).unwrap();
        set_created_at(&conn, "wake-due", "2026-08-30T08:45:00.000Z");
        drop(conn);

        let clock = ScriptedClock::new(
            Utc.with_ymd_and_hms(2026, 8, 30, 8, 30, 0).unwrap(),
            [
                (
                    chrono::Duration::minutes(90),
                    Duration::from_secs(1),
                    WakeReason::Signaled,
                ),
                (
                    chrono::Duration::zero(),
                    Duration::ZERO,
                    WakeReason::Shutdown,
                ),
            ],
        );
        let wake = Arc::new(AutomationWakeSignal::default());

        run_automations_scheduler(home, &crate::api::NoopSessionRuntime, &clock, wake.as_ref())
            .unwrap();

        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        let (state, failure_reason): (String, Option<String>) = conn
            .query_row(
                "SELECT state, failure_reason
                 FROM automation_occurrences
                 WHERE automation_id = 'wake-due'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "recovery_required", "{failure_reason:?}");
        assert!(failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("restart reconciliation")));
    }

    #[test]
    fn mutation_racing_an_active_pass_is_not_lost_before_the_next_wait() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().to_path_buf();
        crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        insert_definition(&conn, &definition("first-due")).unwrap();
        set_created_at(&conn, "first-due", "2026-08-29T08:00:00.000Z");
        drop(conn);

        let (first_started_tx, first_started_rx) = sync_channel(0);
        let (first_release_tx, first_release_rx) = sync_channel(0);
        let (second_started_tx, second_started_rx) = sync_channel(0);
        let runtime = Arc::new(BlockingFirstLaunchRuntime {
            launches: AtomicUsize::new(0),
            first_started: first_started_tx,
            first_release: Mutex::new(first_release_rx),
            second_started: second_started_tx,
        });
        let clock = Arc::new(FixedSystemClock {
            now: Utc.with_ymd_and_hms(2026, 8, 30, 10, 0, 0).unwrap(),
            system: SystemAutomationClock::default(),
        });
        let wake = Arc::new(AutomationWakeSignal::default());
        let scheduler_home = home.clone();
        let scheduler_runtime = Arc::clone(&runtime);
        let scheduler_clock = Arc::clone(&clock);
        let scheduler_wake = Arc::clone(&wake);
        let scheduler = std::thread::spawn(move || {
            run_automations_scheduler(
                &scheduler_home,
                scheduler_runtime.as_ref(),
                scheduler_clock.as_ref(),
                scheduler_wake.as_ref(),
            )
        });

        first_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("startup dispatch should reach the blocking runtime");
        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        insert_definition(&conn, &definition("second-due")).unwrap();
        set_created_at(&conn, "second-due", "2026-08-29T08:00:00.000Z");
        drop(conn);
        wake.wake();
        first_release_tx.send(()).unwrap();

        // This is a hang guard far below the 60-second periodic deadline, not
        // a promptness assertion. The real wake must start the second pass.
        let second_started = second_started_rx.recv_timeout(Duration::from_secs(5));
        wake.shutdown();
        scheduler.join().unwrap().unwrap();
        second_started.expect("the pass-racing wake should dispatch the second definition");
        assert_eq!(runtime.launches.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn scheduler_start_does_not_block_daemon_readiness_on_due_dispatch() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        insert_definition(&conn, &definition("startup-blocked")).unwrap();
        set_created_at(&conn, "startup-blocked", "2020-01-01T08:00:00.000Z");
        drop(conn);

        let (started_tx, started_rx) = sync_channel(0);
        let (release_tx, release_rx) = sync_channel(0);
        let runtime = Arc::new(BlockingRejectedLaunchRuntime {
            started: started_tx,
            release: Mutex::new(release_rx),
        });

        let scheduler_home = home.to_path_buf();
        let (handle_tx, handle_rx) = sync_channel(1);
        let starter = std::thread::spawn(move || {
            let _ = handle_tx.send(start_automations_scheduler(&scheduler_home, runtime));
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("startup pass should begin");

        let returned_before_dispatch = handle_rx.try_recv();
        let returned_promptly = returned_before_dispatch.is_ok();
        release_tx.send(()).unwrap();
        let handle = match returned_before_dispatch {
            Ok(result) => result.unwrap(),
            Err(_) => handle_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("scheduler start should eventually return")
                .unwrap(),
        };
        starter.join().unwrap();
        handle.request_shutdown();
        handle.shutdown().unwrap();
        assert!(
            returned_promptly,
            "scheduler startup must not wait for due runtime dispatch"
        );
    }

    #[test]
    fn shutdown_racing_preownership_launch_restores_retryable_occurrence() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().to_path_buf();
        crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        insert_definition(&conn, &definition("shutdown-retry")).unwrap();
        set_created_at(&conn, "shutdown-retry", "2020-01-01T08:00:00.000Z");
        drop(conn);

        let (started_tx, started_rx) = sync_channel(0);
        let (release_tx, release_rx) = sync_channel(0);
        let runtime = Arc::new(BlockingRejectedLaunchRuntime {
            started: started_tx,
            release: Mutex::new(release_rx),
        });
        let clock = Arc::new(FixedSystemClock {
            now: Utc.with_ymd_and_hms(2026, 8, 30, 10, 0, 0).unwrap(),
            system: SystemAutomationClock::default(),
        });
        let wake = Arc::new(AutomationWakeSignal::default());
        let scheduler_home = home.clone();
        let scheduler_clock = Arc::clone(&clock);
        let scheduler_wake = Arc::clone(&wake);
        let scheduler = std::thread::spawn(move || {
            run_automations_scheduler(
                &scheduler_home,
                runtime.as_ref(),
                scheduler_clock.as_ref(),
                scheduler_wake.as_ref(),
            )
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("startup dispatch should reach the blocked runtime");

        wake.shutdown();
        release_tx.send(()).unwrap();
        scheduler.join().unwrap().unwrap();

        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        let (state, lease_owner, failure_reason): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT state, lease_owner, failure_reason
                 FROM automation_occurrences
                 WHERE automation_id = 'shutdown-retry'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(state, "planned");
        assert_eq!(lease_owner, None);
        assert_eq!(failure_reason, None);
        let run_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM automation_runs", [], |row| row.get(0))
            .unwrap();
        let session_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(run_count, 0);
        assert_eq!(session_count, 0);
    }

    // The plain/base-v1 mock runtime exercises durable scheduler recovery across a
    // real process exit. It does not certify native process-tree containment.

    struct RecoveryGateClock {
        now: DateTime<Utc>,
        ready: SyncSender<()>,
        release: Mutex<Receiver<()>>,
    }

    impl AutomationClock for RecoveryGateClock {
        fn now_utc(&self) -> DateTime<Utc> {
            self.now
        }

        fn monotonic_now(&self) -> MonotonicInstant {
            MonotonicInstant::ZERO
        }

        fn sleep_until_or_wake(
            &self,
            _deadline: MonotonicInstant,
            wake: &AutomationWakeSignal,
            _observed_generation: u64,
        ) -> WakeReason {
            // Startup completed before this call. Do not hold the wake mutex:
            // shutdown must remain able to request cancellation while we are gated.
            self.ready.send(()).expect("report completed startup pass");
            self.release
                .lock()
                .unwrap()
                .recv()
                .expect("release scheduler gate");
            assert!(wake.is_shutdown(), "release only after requesting shutdown");
            WakeReason::Shutdown
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct RecoveryRow {
        // occurrence, run, attempt, session, scheduler generation, attempt number, occurrence fence
        identity: (String, String, String, String, i64, i64, i64),
        // occurrence, run, attempt, session
        states: [String; 4],
        reason: Option<String>,
        settled_at: Option<String>,
    }

    fn recovery_rows(conn: &rusqlite::Connection) -> Vec<RecoveryRow> {
        let mut statement = conn
            .prepare(
                "SELECT o.id, r.id, a.id, s.id, o.scheduler_generation, a.attempt_number,
                    o.state, r.status, a.state, s.status, a.state_reason, a.settled_at, o.attempt
             FROM automation_occurrences o
             JOIN automation_runs r ON r.occurrence_id = o.id
             JOIN automation_attempts a ON a.run_id = r.id AND a.occurrence_id = o.id
                 AND a.occurrence_fence_generation = o.attempt
             JOIN sessions s ON s.id = r.session_id AND s.id = a.session_id
             ORDER BY o.automation_id",
            )
            .unwrap();
        let rows = statement
            .query_map([], |row| {
                Ok(RecoveryRow {
                    identity: (
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(12)?,
                    ),
                    states: [row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?],
                    reason: row.get(10)?,
                    settled_at: row.get(11)?,
                })
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let counts: [i64; 4] = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM automation_occurrences),
                    (SELECT COUNT(*) FROM automation_runs),
                    (SELECT COUNT(*) FROM automation_attempts),
                    (SELECT COUNT(*) FROM sessions)",
                [],
                |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?]),
            )
            .unwrap();
        assert_eq!(
            counts, [3; 4],
            "no missing or duplicate lifecycle identities"
        );
        assert_eq!(rows.len(), 3, "every identity must remain fully correlated");
        rows
    }

    fn assert_unreconciled_running(rows: &[RecoveryRow]) {
        for row in rows {
            assert_eq!(
                row.states,
                ["running", "running", "started", "running"],
                "{row:?}"
            );
            assert_eq!(row.reason, None, "the shutdown tail must not have run");
            assert_eq!(row.settled_at, None);
            assert_eq!(row.identity.5, 1);
        }
    }

    fn recovery_gate(now: DateTime<Utc>) -> (Arc<RecoveryGateClock>, Receiver<()>, SyncSender<()>) {
        let (ready_tx, ready_rx) = sync_channel(1);
        let (release_tx, release_rx) = sync_channel(1);
        (
            Arc::new(RecoveryGateClock {
                now,
                ready: ready_tx,
                release: Mutex::new(release_rx),
            }),
            ready_rx,
            release_tx,
        )
    }

    #[test]
    fn detached_scheduler_process_exit_preserves_attempts_for_startup_recovery() {
        const CHILD_HOME: &str = "COVEN_TEST_DETACHED_SCHEDULER_HOME";
        const TEST_NAME: &str = "automations::daemon_tick::tests::detached_scheduler_process_exit_preserves_attempts_for_startup_recovery";
        // Completion guard only. No production deadline or test parallelism change.
        const HANG_GUARD: Duration = Duration::from_secs(60);
        let launched_at = Utc.with_ymd_and_hms(2026, 9, 1, 10, 0, 0).unwrap();
        let restarted_at = launched_at + chrono::Duration::seconds(1);

        if let Some(home) = std::env::var_os(CHILD_HOME) {
            let home = PathBuf::from(home);
            crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
            let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
            for id in ["detached-one", "detached-two", "detached-three"] {
                insert_definition(&conn, &definition(id)).unwrap();
                set_created_at(&conn, id, "2026-08-31T08:00:00.000Z");
            }
            let (started_tx, started_rx) = sync_channel(3);
            let (clock, ready, _release) = recovery_gate(launched_at);
            let handle = start_automations_scheduler_with_clock(
                &home,
                Arc::new(NotifyingRunningRuntime {
                    started: started_tx,
                }),
                clock,
            )
            .unwrap();
            ready
                .recv_timeout(HANG_GUARD)
                .expect("first startup pass must finish");
            let sessions: BTreeSet<_> = (0..3).map(|_| started_rx.try_recv().unwrap()).collect();
            assert_eq!(sessions.len(), 3);
            handle.request_shutdown();
            handle.finish_shutdown(Instant::now()).unwrap();
            let rows = recovery_rows(&conn);
            assert_unreconciled_running(&rows);
            assert_eq!(
                rows.iter()
                    .map(|row| row.identity.3.clone())
                    .collect::<BTreeSet<_>>(),
                sessions
            );
            let error =
                super::super::leadership::SchedulerLeadership::acquire(&home, &conn, restarted_at)
                    .err()
                    .expect("detachment must retain the live worker's exclusive leadership");
            assert!(
                error
                    .to_string()
                    .contains("automations scheduler leadership is already held"),
                "{error:#}"
            );
            // Exit while the worker is still gated. In particular, do not drop the
            // release sender and permit the old shutdown tail to contaminate proof.
            std::process::exit(0);
        }

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        struct OwnedHelper(std::process::Child);
        impl Drop for OwnedHelper {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let stdout_path = home.join("detached-helper.stdout");
        let stderr_path = home.join("detached-helper.stderr");
        let helper_started = Instant::now();
        let mut child = OwnedHelper(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env(CHILD_HOME, home)
                .stdout(std::fs::File::create(&stdout_path).unwrap())
                .stderr(std::fs::File::create(&stderr_path).unwrap())
                .spawn()
                .unwrap(),
        );
        // Outer hang guard includes process startup and the child's own guard.
        // File-backed logs avoid a full pipe preventing the child from exiting.
        let deadline = helper_started + HANG_GUARD + HANG_GUARD;
        let result = loop {
            match child.0.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Err(error) => break Err(error),
                Ok(None) if Instant::now() >= deadline => {
                    break Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "detached helper exceeded hang guard after {:?}",
                            helper_started.elapsed()
                        ),
                    ))
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            }
        };
        drop(child); // Kill and reap before inspecting logs or asserting failure.
        let stdout = std::fs::read_to_string(&stdout_path).unwrap_or_default();
        let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        assert!(
            result.as_ref().is_ok_and(|status| status.success()),
            "child failed: {result:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(stderr.contains("detaching for process exit"));

        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        let before = recovery_rows(&conn);
        assert_unreconciled_running(&before);
        let previous_authority: (String, i64) = conn
            .query_row(
                "SELECT owner_id, generation FROM automation_scheduler_authority WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        for row in &before {
            assert_eq!(row.identity.4, previous_authority.1);
            assert!(row.identity.6 >= 1);
        }
        let restarted_iso = restarted_at.millis_z();
        assert_eq!(
            crate::store::mark_running_sessions_orphaned(&conn, &restarted_iso).unwrap(),
            3
        );

        let (started_tx, started_rx) = sync_channel(4);
        let (clock, ready, release) = recovery_gate(restarted_at);
        let mut handle = start_automations_scheduler_with_clock(
            home,
            Arc::new(NotifyingRunningRuntime {
                started: started_tx,
            }),
            clock,
        )
        .unwrap();
        let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ready
                .recv_timeout(HANG_GUARD)
                .expect("successor startup must finish");
            // Snapshot BEFORE this successor's own shutdown reconciliation runs.
            let recovered = recovery_rows(&conn);
            assert!(
                matches!(
                    started_rx.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                ),
                "restart must not dispatch a duplicate of an already executed attempt"
            );
            let authority: (String, i64) = conn
                .query_row(
                    "SELECT owner_id, generation FROM automation_scheduler_authority WHERE id = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_ne!(authority.0, previous_authority.0);
            assert!(authority.1 > previous_authority.1);
            for (old, row) in before.iter().zip(&recovered) {
                assert_eq!(row.identity, old.identity);
                assert_eq!(
                    row.states,
                    ["running", "running", "failed", "killed"],
                    "{row:?}"
                );
                assert_eq!(
                    row.reason.as_deref(),
                    Some("session killed; held for an operator retry until the run's deadline")
                );
                assert_eq!(row.settled_at.as_deref(), Some(restarted_iso.as_str()));
            }
        }));
        // Also clean up on assertion failure, preserving the original failure.
        handle.request_shutdown();
        let _ = release.send(());
        let cleanup = handle.shutdown_and_join_until(Instant::now() + HANG_GUARD);
        if let Err(error) = cleanup {
            // A live worker can still write: retain its home instead of deleting it.
            let retained = temp.keep();
            eprintln!(
                "successor cleanup failed; retained {}: {error:#}",
                retained.display()
            );
            if let Err(panic) = checked {
                std::panic::resume_unwind(panic);
            }
            panic!("successor did not join: {error:#}");
        }
        if let Err(panic) = checked {
            std::panic::resume_unwind(panic);
        }
        // The held runs have no work to reconcile, so the successor's graceful
        // shutdown leaves them retryable until their deadline (#1432).
        for (old, row) in before.iter().zip(recovery_rows(&conn)) {
            assert_eq!(row.identity, old.identity);
            assert_eq!(row.states, ["running", "running", "failed", "killed"]);
            assert_eq!(
                row.reason.as_deref(),
                Some("session killed; held for an operator retry until the run's deadline")
            );
            assert_eq!(row.settled_at.as_deref(), Some(restarted_iso.as_str()));
        }
    }

    #[test]
    fn completed_scheduler_shutdown_marks_every_active_attempt_for_restart_reconciliation() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        let automation_ids = [
            "shutdown-reconciliation-one",
            "shutdown-reconciliation-two",
            "shutdown-reconciliation-three",
        ];
        for automation_id in automation_ids {
            insert_definition(&conn, &definition(automation_id)).unwrap();
            set_created_at(&conn, automation_id, "2020-01-01T08:00:00.000Z");
        }
        drop(conn);

        let (started_tx, started_rx) = sync_channel(automation_ids.len());
        let mut handle = start_automations_scheduler(
            home,
            Arc::new(NotifyingRunningRuntime {
                started: started_tx,
            }),
        )
        .unwrap();
        // Hang guard only: the channel proves every runtime ownership record
        // exists before the bounded drain begins.
        let started_sessions: BTreeSet<String> = (0..automation_ids.len())
            .map(|_| {
                started_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("startup pass should establish every runtime ownership")
            })
            .collect();
        assert_eq!(started_sessions.len(), automation_ids.len());

        // This test asserts the completed worker's durable tail. Production
        // shutdown may detach on its deadline; the process-exit regression
        // separately proves restart recovery without that tail's marker.
        handle
            .shutdown_and_join_until(Instant::now() + Duration::from_secs(60))
            .unwrap();

        let conn = crate::store::open_store(&home.join("coven.sqlite3")).unwrap();
        let lifecycle: Vec<(String, String, String, Option<String>, String, String)> = conn
            .prepare(
                "SELECT o.automation_id, o.state, a.state, a.state_reason, r.status, s.status
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 JOIN sessions AS s ON s.id = r.session_id
                 WHERE o.automation_id IN (
                    'shutdown-reconciliation-one',
                    'shutdown-reconciliation-two',
                    'shutdown-reconciliation-three'
                 )
                 ORDER BY o.automation_id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            lifecycle.len(),
            automation_ids.len(),
            "completed shutdown must record every active attempt for restart reconciliation"
        );
        for (automation_id, occurrence_state, attempt_state, reason, run_state, session_state) in
            lifecycle
        {
            assert_eq!(occurrence_state, "recovery_required", "{automation_id}");
            assert_eq!(attempt_state, "started", "{automation_id}");
            assert!(
                reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("restart reconciliation")),
                "shutdown must durably explain why `{automation_id}` requires reconciliation"
            );
            assert_eq!(run_state, "running", "{automation_id}");
            assert_eq!(
                session_state, "running",
                "scheduler shutdown must not assume `{automation_id}` stopped"
            );
        }
    }

    #[test]
    fn successful_automation_actions_wake_only_their_registered_home() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        for home in [first.path(), second.path()] {
            crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
        }
        let first_wake = Arc::new(AutomationWakeSignal::default());
        let second_wake = Arc::new(AutomationWakeSignal::default());
        let _first_registration =
            register_scheduler_wake(first.path(), Arc::downgrade(&first_wake)).unwrap();
        let _second_registration =
            register_scheduler_wake(second.path(), Arc::downgrade(&second_wake)).unwrap();

        let invalid_body = json!({
            "action": "coven.automations.definition.create.v1",
            "adoptionKey": "adopt:create:wake-test:invalid",
            "definition": []
        })
        .to_string();
        let invalid_response = crate::api::handle_request_with_body(
            "POST",
            "/api/v1/actions",
            first.path(),
            None,
            Some(&invalid_body),
        )
        .unwrap();
        assert_eq!(invalid_response.status, 400);
        assert_eq!(first_wake.generation(), 0);

        let body = json!({
            "action": "coven.automations.definition.create.v1",
            "adoptionKey": "adopt:create:wake-test:0001",
            "definition": {
                "schemaVersion": 1,
                "id": "wake-test",
                "name": "Wake test",
                "status": "ACTIVE",
                "rrule": "FREQ=DAILY;BYHOUR=9",
                "timezone": "utc",
                "misfire": "latest",
                "overlap": "forbid",
                "timeoutMinutes": 30,
                "runtime": "coven-code",
                "cwd": "/work/project",
                "prompt": "Do the thing."
            }
        })
        .to_string();

        let response = crate::api::handle_request_with_body(
            "POST",
            "/api/v1/actions",
            first.path(),
            None,
            Some(&body),
        )
        .unwrap();

        assert_eq!(response.status, 200);
        assert_eq!(first_wake.generation(), 1);
        assert_eq!(second_wake.generation(), 0);

        let run_body = json!({
            "action": "coven.automations.run",
            "id": "wake-test"
        })
        .to_string();
        let run_response = crate::api::handle_request_with_body(
            "POST",
            "/api/v1/actions",
            first.path(),
            None,
            Some(&run_body),
        )
        .unwrap();

        assert_eq!(run_response.status, 200);
        assert_eq!(first_wake.generation(), 2);
        assert_eq!(second_wake.generation(), 0);
    }

    #[test]
    fn wake_and_shutdown_are_observed_without_a_wall_clock_sleep() {
        let clock = SystemAutomationClock::default();
        let wake = AutomationWakeSignal::default();
        let deadline = clock
            .monotonic_now()
            .saturating_add(Duration::from_secs(60));

        wake.wake();
        assert_eq!(
            clock.sleep_until_or_wake(deadline, &wake, 0),
            WakeReason::Signaled
        );

        let observed_generation = wake.generation();
        wake.shutdown();
        assert_eq!(
            clock.sleep_until_or_wake(deadline, &wake, observed_generation),
            WakeReason::Shutdown
        );
    }

    #[test]
    fn scheduler_handle_wakes_joins_and_unregisters_its_home() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        crate::store::initialize_store(&home.join("coven.sqlite3")).unwrap();
        let mut handle =
            start_automations_scheduler(home, Arc::new(crate::api::NoopSessionRuntime)).unwrap();

        assert!(wake_automations_scheduler(home));
        // This is a completion guard for the test, not the daemon's shutdown
        // contract. The production shutdown path may detach on its deadline;
        // unregistering can only be asserted after the worker actually joins.
        handle
            .shutdown_and_join_until(Instant::now() + Duration::from_secs(60))
            .unwrap();
        assert!(!wake_automations_scheduler(home));
    }
}
