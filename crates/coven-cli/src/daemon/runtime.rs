use super::*;

#[derive(Default)]
pub struct LiveSessionRuntime {
    pub(super) registration: crate::store::registration::RegistrationWriter,
    pub(super) store_pool: crate::store::pool::StorePool,
    pub(super) host_worker: Option<crate::host_sync::Workers>,
    pub(super) coven_home: Option<PathBuf>,
    pub(super) event_writer: Option<crate::event_writer::EventWriter>,
    pub(super) adoption_resolution: Option<crate::adoption_resolution::ResolutionHealth>,
    pub(super) sessions: Arc<Mutex<HashMap<String, LiveSessionHandle>>>,
    pub(super) main_session_starts:
        Mutex<HashMap<String, Arc<crate::main_session_start::StartupMonitor>>>,
    pub(super) shutting_down: AtomicBool,
    pub(super) launch_gate: Arc<LiveLaunchGate>,
    /// Every session this daemon registered, followed by the liveness sweep
    /// until the store settles it (#1196).
    pub(super) liveness: Mutex<HashMap<String, TrackedRegistration>>,
    /// The harness a test's scoped read launches run, in place of the one
    /// `PATH` resolves.
    #[cfg(all(test, unix))]
    pub(super) scoped_harness: Option<PathBuf>,
}

/// What a Runtime Authority launch runs under.
pub(super) enum EnvelopeLaunch {
    /// An envelope whose arguments alone contain the harness: one of
    /// `runtime_envelope::LAUNCHABLE`.
    Args(&'static crate::automations::runtime_envelope::RuntimeEnvelope),
    /// The scoped read envelope, admitted by `trusted_launch::prepare` under
    /// the store gate. It runs in its empty launch folder with exactly its
    /// own environment.
    #[cfg(unix)]
    Scoped(Box<crate::automations::scoped_read::admission::Prepared>),
}

/// One registration the liveness sweep follows. Holding the registration
/// itself, not just the id, keeps a sweep that saw an older registration from
/// settling or releasing a newer one under the same id.
pub(super) struct TrackedRegistration {
    pub(super) registration: Arc<LiveSessionRegistration>,
    pub(super) missing_since: Option<Instant>,
}

/// A registration whose harness stayed missing for the whole grace period.
pub(super) struct LostSession {
    pub(super) id: String,
    pub(super) registration: Arc<LiveSessionRegistration>,
}

#[cfg(test)]
std::thread_local! {
    pub(super) static LIVE_LAUNCH_DRAIN_WAITS: std::cell::RefCell<Option<std::sync::mpsc::SyncSender<Duration>>> = const { std::cell::RefCell::new(None) };
}

#[derive(Default)]
pub(super) struct LiveLaunchGate {
    pub(super) state: Mutex<LiveLaunchGateState>,
    pub(super) drained: Condvar,
}

#[derive(Default)]
pub(super) struct LiveLaunchGateState {
    pub(super) closed: bool,
    pub(super) next_id: u64,
    pub(super) in_flight: HashMap<u64, Option<SharedLaunchKiller>>,
}

pub(super) struct LiveLaunchAdmission {
    pub(super) gate: Arc<LiveLaunchGate>,
    pub(super) id: u64,
    pub(super) active: bool,
}

#[derive(Clone)]
pub(super) struct SharedLaunchKiller {
    pub(super) killer: Arc<Mutex<Box<dyn RuntimeKiller>>>,
}

impl RuntimeKiller for SharedLaunchKiller {
    fn kill(&mut self) -> Result<()> {
        match self.killer.lock() {
            Ok(mut killer) => killer.kill(),
            Err(poisoned) => poisoned.into_inner().kill(),
        }
    }

    fn signal_shutdown(&mut self) -> Result<()> {
        match self.killer.lock() {
            Ok(mut killer) => killer.signal_shutdown(),
            Err(poisoned) => poisoned.into_inner().signal_shutdown(),
        }
    }

    fn wait_for_shutdown_quiescence(&mut self, timeout: Duration) -> Result<()> {
        match self.killer.lock() {
            Ok(mut killer) => killer.wait_for_shutdown_quiescence(timeout),
            Err(poisoned) => poisoned.into_inner().wait_for_shutdown_quiescence(timeout),
        }
    }

    fn process_group(&self) -> Option<u32> {
        match self.killer.lock() {
            Ok(killer) => killer.process_group(),
            Err(poisoned) => poisoned.into_inner().process_group(),
        }
    }
}

impl LiveLaunchGate {
    pub(super) fn begin(self: &Arc<Self>) -> Result<LiveLaunchAdmission> {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if state.closed {
            return Err(anyhow::Error::new(
                crate::api::RuntimeLaunchAdmissionClosedError,
            ));
        }
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state.in_flight.insert(id, None);
        Ok(LiveLaunchAdmission {
            gate: Arc::clone(self),
            id,
            active: true,
        })
    }

    pub(super) fn close_and_wait(&self) -> Result<()> {
        self.close_and_wait_before(None)
    }

    pub(super) fn close_and_wait_before(&self, outer_deadline: Option<Instant>) -> Result<()> {
        const ADMISSION_DRAIN_BUDGET: Duration = Duration::from_millis(500);
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.closed = true;
        // A published entry owns an exact tree and is signaled immediately.
        // An unpublished entry never holds this mutex across OS spawn: if its
        // closure resumes, `publish` observes the closed gate and terminates
        // that exact tree before returning it. Piped Unix launches also carry
        // an out-of-process owner-pipe guardian across this pre-publication
        // window; Windows strict launches carry a KILL_ON_JOB_CLOSE handle as
        // soon as their suspended CreateProcess call returns.
        let mut provisional = state
            .in_flight
            .values()
            .filter_map(Clone::clone)
            .collect::<Vec<_>>();
        drop(state);
        let mut failures = Vec::new();
        for killer in &mut provisional {
            if let Err(error) = killer.signal_shutdown() {
                failures.push(format!("{error:#}"));
            }
        }

        let deadline = Instant::now() + ADMISSION_DRAIN_BUDGET;
        let deadline = outer_deadline.map_or(deadline, |outer| outer.min(deadline));
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        while !state.in_flight.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            #[cfg(test)]
            LIVE_LAUNCH_DRAIN_WAITS.with(|slot| {
                if let Some(observer) = slot.borrow().as_ref() {
                    let _ = observer.try_send(remaining);
                }
            });
            let waited = self.drained.wait_timeout(state, remaining);
            state = match waited {
                Ok((state, _)) => state,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
        anyhow::ensure!(
            failures.is_empty(),
            "failed to terminate {} provisional launch process tree(s): {}",
            failures.len(),
            failures.join("; ")
        );
        Ok(())
    }
}

impl LiveLaunchAdmission {
    pub(super) fn spawn_owned<T>(
        &self,
        spawn: impl FnOnce(&mut dyn FnMut(Box<dyn RuntimeKiller>) -> Result<()>) -> Result<T>,
    ) -> Result<(T, SharedLaunchKiller)> {
        let mut published = None;
        let mut publish = |killer: Box<dyn RuntimeKiller>| -> Result<()> {
            anyhow::ensure!(
                published.is_none(),
                "live launch killer was published twice"
            );
            let mut shared = SharedLaunchKiller {
                killer: Arc::new(Mutex::new(killer)),
            };
            let mut state = match self.gate.state.lock() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            let accepted = self.active && !state.closed;
            if accepted {
                let slot = state.in_flight.get_mut(&self.id).ok_or_else(|| {
                    anyhow::anyhow!("live launch admission disappeared before spawn ownership")
                })?;
                *slot = Some(shared.clone());
            }
            drop(state);
            if !accepted {
                let cleanup = shared.signal_shutdown().err();
                return match cleanup {
                    Some(error) => Err(anyhow::anyhow!(
                        "daemon is shutting down; rejected spawned session cleanup failed: {error:#}"
                    )),
                    None => Err(anyhow::anyhow!(
                        "daemon is shutting down; refusing to spawn a new live session"
                    )),
                };
            }
            published = Some(shared);
            Ok(())
        };
        let value = match spawn(&mut publish) {
            Ok(value) => value,
            Err(error) => {
                if let Some(mut killer) = published.take() {
                    let cleanup = killer.signal_shutdown().err();
                    return match cleanup {
                        Some(cleanup) => Err(anyhow::anyhow!(
                            "{error:#}; failed to terminate rejected spawned session: {cleanup:#}"
                        )),
                        None => Err(error),
                    };
                }
                return Err(error);
            }
        };
        let killer = published.context("spawn returned without publishing exact ownership")?;
        Ok((value, killer))
    }

    pub(super) fn release(mut self) {
        self.finish();
    }

    pub(super) fn finish(&mut self) {
        if !self.active {
            return;
        }
        let mut state = match self.gate.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.in_flight.remove(&self.id);
        self.active = false;
        if state.in_flight.is_empty() {
            self.gate.drained.notify_all();
        }
    }
}

impl Drop for LiveLaunchAdmission {
    fn drop(&mut self) {
        self.finish();
    }
}

/// What kind of underlying process is bound to a registered live session.
/// PTY sessions take raw text on stdin (we forward `payload.data` as bytes).
/// Stream sessions take newline-delimited JSON; `payload.data` gets wrapped
/// in a `{"type":"user","message":{"role":"user","content":[{...}]}}` envelope
/// before being written to the child. See `docs/chat-persistence.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LiveSessionKind {
    Pty,
    Stream,
    EditTurn,
}

/// Registered live session. `input` and `killer` each sit behind their own
/// `Arc<Mutex<…>>` so `send_input` and `kill_session` can drop the global
/// `sessions` map lock before doing any potentially-blocking I/O (a
/// stream-mode harness whose child has stopped reading stdin will block
/// the write; we don't want that to wedge every other session op,
/// including a concurrent `/kill` to recover).
pub(super) struct LiveSessionHandle {
    pub(super) kind: LiveSessionKind,
    pub(super) input: Arc<Mutex<Box<dyn Write + Send>>>,
    pub(super) killer: Arc<Mutex<Box<dyn RuntimeKiller>>>,
    pub(super) registration: Arc<LiveSessionRegistration>,
    pub(super) process_group: Option<u32>,
}

pub(super) struct LiveSessionRegistration {
    pub(super) exited: AtomicBool,
    pub(super) stream_turns: Mutex<crate::stream_turn_state::StreamTurnState>,
    pub(super) writer: Mutex<Option<crate::maintenance_gate::WriterLease>>,
    pub(super) event_order: Mutex<()>,
    #[cfg(any(windows, test))]
    pub(super) pty_drained: std::sync::OnceLock<std::sync::mpsc::Sender<()>>,
    /// A scoped read launch's admitted launch: the attempt's channel and its
    /// launch folder. The registry owns it for the session's life, and it is
    /// finished when the session exits, is killed or is stopped by shutdown.
    #[cfg(unix)]
    pub(super) scoped: Mutex<Option<crate::automations::scoped_read::admission::Prepared>>,
}

impl LiveSessionRegistration {
    pub(super) fn new(writer: Option<crate::maintenance_gate::WriterLease>) -> Self {
        Self {
            exited: AtomicBool::new(false),
            stream_turns: Mutex::new(crate::stream_turn_state::StreamTurnState::default()),
            writer: Mutex::new(writer),
            event_order: Mutex::new(()),
            #[cfg(any(windows, test))]
            pty_drained: std::sync::OnceLock::new(),
            #[cfg(unix)]
            scoped: Mutex::new(None),
        }
    }

    #[cfg(unix)]
    pub(super) fn hold_scoped(
        &self,
        prepared: crate::automations::scoped_read::admission::Prepared,
    ) {
        *self
            .scoped
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(prepared);
    }

    /// Finishes the session's scoped read launch, if it has one: closes the
    /// channel, so every later call is refused, and removes the launch
    /// folder. Each committed operation is already in the store.
    pub(super) fn finish_scoped(&self) {
        #[cfg(unix)]
        {
            let prepared = self
                .scoped
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(prepared) = prepared {
                prepared.finish();
            }
        }
    }

    pub(super) fn stream_status_observer(
        self: &Arc<Self>,
        mut startup: Option<pty_runner::PipedStatusObserver>,
    ) -> pty_runner::PipedStatusObserver {
        let registration = Arc::clone(self);
        Box::new(move |source, bytes| {
            if source == pty_runner::PipedOutputSource::Stdout {
                if let Ok(mut turns) = registration.stream_turns.lock() {
                    turns.observe(bytes);
                }
            }
            if let Some(observer) = startup.as_mut() {
                observer(source, bytes);
            }
        })
    }

    pub(super) fn release_writer(&self) {
        if let Ok(mut writer) = self.writer.lock() {
            drop(writer.take());
        }
    }
}

pub(super) struct LiveSessionExitCleanup {
    pub(super) session_id: String,
    pub(super) sessions: Weak<Mutex<HashMap<String, LiveSessionHandle>>>,
    pub(super) registration: Arc<LiveSessionRegistration>,
}

impl LiveSessionExitCleanup {
    pub(super) fn mark_exited(&self) {
        self.mark_exited_with_poison_reporter(|| {
            eprintln!(
                "coven daemon: live session registry lock poisoned while reaping a session; recovering cleanup"
            );
        });
    }

    pub(super) fn mark_exited_with_poison_reporter(&self, report_poisoned: impl FnOnce()) {
        // Publish the exit before touching the registry. If the child wins the
        // race with `register_kind_with_registration`, the registration path
        // sees this flag and drops the newly inserted handle itself.
        self.registration.exited.store(true, Ordering::Release);

        let Some(sessions) = self.sessions.upgrade() else {
            return;
        };
        let (mut sessions, was_poisoned) = match sessions.lock() {
            Ok(sessions) => (sessions, false),
            Err(poisoned) => (poisoned.into_inner(), true),
        };
        let is_current_registration = sessions
            .get(&self.session_id)
            .is_some_and(|handle| Arc::ptr_eq(&handle.registration, &self.registration));
        let removed = if is_current_registration {
            sessions.remove(&self.session_id)
        } else {
            None
        };
        drop(sessions);
        drop(removed);
        self.registration.release_writer();
        self.registration.finish_scoped();
        if was_poisoned {
            report_poisoned();
        }
    }
}

impl LiveSessionRuntime {
    #[cfg(test)]
    pub fn with_coven_home(coven_home: PathBuf) -> Self {
        Self::try_with_coven_home(coven_home)
            .expect("daemon event writer must start for a live session runtime")
    }

    pub fn try_with_coven_home(coven_home: PathBuf) -> Result<Self> {
        let event_writer = crate::event_writer::EventWriter::start(coven_home.clone())?;
        // The ready event writer retains its initialized connection throughout
        // service, including WAL reader state. Health uses only this immutable
        // snapshot; each request still checks durable continuity itself.
        let adoption_resolution = crate::adoption_resolution::store::readiness(&coven_home).ok();
        Ok(Self {
            registration: crate::store::registration::RegistrationWriter::with_turns(
                event_writer.write_turns(),
            ),
            store_pool: Default::default(),
            host_worker: Some(crate::host_sync::Workers::new(&coven_home)),
            coven_home: Some(coven_home),
            event_writer: Some(event_writer),
            adoption_resolution,
            sessions: Arc::default(),
            main_session_starts: Mutex::default(),
            shutting_down: AtomicBool::new(false),
            launch_gate: Arc::default(),
            liveness: Mutex::default(),
            #[cfg(all(test, unix))]
            scoped_harness: None,
        })
    }

    /// Runs scoped read launches with `harness`, for tests.
    #[cfg(all(test, unix))]
    pub(crate) fn with_scoped_harness(mut self, harness: PathBuf) -> Self {
        self.scoped_harness = Some(harness);
        self
    }

    /// The harness executable a scoped read launch runs: admission runs it
    /// with nothing on `PATH` but its own folder, so it must be resolved
    /// here, from the daemon's `PATH`.
    #[cfg(unix)]
    pub(super) fn scoped_harness_program(&self, harness: &str) -> Result<PathBuf> {
        #[cfg(test)]
        if let Some(program) = &self.scoped_harness {
            return Ok(program.clone());
        }
        let specs = crate::harness::configured_harness_specs()?;
        let spec = specs
            .iter()
            .find(|spec| spec.id == harness)
            .with_context(|| format!("harness `{harness}` is not configured"))?;
        let program = PathBuf::from(crate::harness::spawn_executable_for_platform(
            &spec.executable,
        ));
        if program.is_absolute() {
            return Ok(program);
        }
        std::env::var_os("PATH")
            .and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|folder| folder.join(&program))
                    .find(|candidate| crate::install_conflict::is_runnable(candidate))
            })
            .with_context(|| format!("`{}` is not on PATH", program.display()))
            .context(crate::automations::missions::MissingHarness)
    }

    /// Admits a scoped read launch for `projection` through
    /// `trusted_launch::prepare`, on the daemon's own store connection. Any
    /// refusal fails before anything starts.
    #[cfg(unix)]
    pub(super) fn prepare_scoped_launch(
        &self,
        launch: &SessionLaunch,
        projection: &crate::automations::authority_projection::AutomationAuthorityConsumerProjection,
    ) -> Result<crate::automations::scoped_read::admission::Prepared> {
        use crate::automations::contract::authority::AuthorityProfileErrorCode;
        let refused = |code, detail: String| {
            anyhow::Error::new(crate::api::RuntimeAuthorityLaunchRefused { code, detail })
        };
        let unavailable =
            |detail| refused(AuthorityProfileErrorCode::TrustedStateUnavailable, detail);
        let coven_home = self
            .coven_home
            .as_deref()
            .ok_or_else(|| unavailable("a scoped read launch requires COVEN_HOME".to_owned()))?;
        let conn = crate::store::open_store(&crate::api::store_path(coven_home))
            .map_err(|error| unavailable(format!("{error:#}")))?;
        let program = self
            .scoped_harness_program(&launch.harness)
            .map_err(|error| {
                refused(
                    AuthorityProfileErrorCode::RuntimeDowngrade,
                    format!("{error:#}"),
                )
            })?;
        let relay = std::env::current_exe()
            .map_err(|error| unavailable(format!("the relay cannot be located: {error}")))?;
        let owner_home = dirs_next::home_dir();
        let scoped = crate::automations::trusted_launch::ScopedLaunch {
            coven_home,
            projection,
            harness: &launch.harness,
            session_id: &launch.id,
            project: Path::new(&launch.cwd),
            program: &program,
            relay: &relay,
            owner_home: owner_home.as_deref(),
            deadline: run_deadline(&conn, projection.attempt_id.as_str()),
        };
        crate::automations::trusted_launch::prepare(&conn, &scoped, UtcTime::now())
            .map_err(|refusal| refused(refusal.code(), refusal.to_string()))
    }

    pub(super) fn begin_launch(&self) -> Result<LiveLaunchAdmission> {
        self.launch_gate.begin()
    }

    #[allow(dead_code)]
    pub fn register(
        &self,
        session_id: String,
        input: Box<dyn Write + Send>,
        killer: Box<dyn RuntimeKiller>,
    ) -> Result<()> {
        self.register_kind(session_id, LiveSessionKind::Pty, input, killer)
    }

    pub(super) fn register_kind(
        &self,
        session_id: String,
        kind: LiveSessionKind,
        input: Box<dyn Write + Send>,
        killer: Box<dyn RuntimeKiller>,
    ) -> Result<()> {
        self.register_kind_with_registration(
            session_id,
            kind,
            input,
            killer,
            Arc::new(LiveSessionRegistration::new(None)),
        )
    }

    pub(super) fn register_kind_with_registration(
        &self,
        session_id: String,
        kind: LiveSessionKind,
        input: Box<dyn Write + Send>,
        mut killer: Box<dyn RuntimeKiller>,
        registration: Arc<LiveSessionRegistration>,
    ) -> Result<()> {
        if self.shutting_down.load(Ordering::Acquire) {
            return reject_registration_during_shutdown(killer.as_mut());
        }
        self.register_kind_after_initial_shutdown_check(
            session_id,
            kind,
            input,
            killer,
            registration,
        )
    }

    pub(super) fn register_kind_after_initial_shutdown_check(
        &self,
        session_id: String,
        kind: LiveSessionKind,
        input: Box<dyn Write + Send>,
        mut killer: Box<dyn RuntimeKiller>,
        registration: Arc<LiveSessionRegistration>,
    ) -> Result<()> {
        let process_group = killer.process_group();
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?;
        if self.shutting_down.load(Ordering::Acquire) {
            // The launch may have passed the first admission check and spawned
            // while shutdown was waiting for this registry lock. Never run a
            // potentially blocking process-tree kill while holding that lock.
            drop(sessions);
            return reject_registration_during_shutdown(killer.as_mut());
        }
        let replaced = sessions.insert(
            session_id.clone(),
            LiveSessionHandle {
                kind,
                input: Arc::new(Mutex::new(input)),
                killer: Arc::new(Mutex::new(killer)),
                registration: Arc::clone(&registration),
                process_group,
            },
        );
        let removed = if registration.exited.load(Ordering::Acquire)
            && sessions
                .get(&session_id)
                .is_some_and(|handle| Arc::ptr_eq(&handle.registration, &registration))
        {
            sessions.remove(&session_id)
        } else {
            None
        };
        drop(sessions);
        drop(replaced);
        drop(removed);
        self.track_liveness(session_id, registration);
        Ok(())
    }

    pub(super) fn track_liveness(
        &self,
        session_id: String,
        registration: Arc<LiveSessionRegistration>,
    ) {
        self.liveness
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                session_id,
                TrackedRegistration {
                    registration,
                    missing_since: None,
                },
            );
    }

    /// Registrations whose harness has been missing for at least
    /// [`LOST_SESSION_GRACE`] as of `now`. A harness is missing once its
    /// registration has left the live registry, or while its process group
    /// is gone according to `group_live`. The second case catches an exit
    /// observer that never returned.
    pub(super) fn lost_sessions(
        &self,
        now: Instant,
        group_live: impl Fn(u32) -> bool,
    ) -> Vec<LostSession> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Vec::new();
        }
        let registered: Vec<(String, Arc<LiveSessionRegistration>, Option<u32>)> = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|(id, handle)| {
                (
                    id.clone(),
                    Arc::clone(&handle.registration),
                    handle.process_group,
                )
            })
            .collect();
        // Probe outside the registry lock, which also guards input and kill.
        let live: HashMap<String, Arc<LiveSessionRegistration>> = registered
            .into_iter()
            .filter(|(_, _, group)| group.is_none_or(&group_live))
            .map(|(id, registration, _)| (id, registration))
            .collect();
        let mut liveness = self
            .liveness
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut lost = Vec::new();
        for (id, tracked) in liveness.iter_mut() {
            if live
                .get(id)
                .is_some_and(|registration| Arc::ptr_eq(registration, &tracked.registration))
            {
                tracked.missing_since = None;
                continue;
            }
            let since = *tracked.missing_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= LOST_SESSION_GRACE {
                lost.push(LostSession {
                    id: id.clone(),
                    registration: Arc::clone(&tracked.registration),
                });
            }
        }
        lost.sort_by(|left, right| left.id.cmp(&right.id));
        lost
    }

    /// Orphan each lost session whose row still says `running`, release the
    /// registry handle a stuck exit observer would otherwise hold until
    /// restart, and stop tracking it. Returns the ids this call orphaned.
    /// A row that is already terminal, external, or gone keeps its status.
    /// A late exit still overwrites `orphaned` with the harness's real result.
    pub(super) fn settle_lost_sessions(
        &self,
        conn: &rusqlite::Connection,
        lost: &[LostSession],
        updated_at: &str,
    ) -> Vec<String> {
        let mut orphaned = Vec::new();
        let mut settled = Vec::new();
        for session in lost {
            if !self.still_missing(session) {
                continue;
            }
            match crate::store::mark_session_orphaned_if_running(conn, &session.id, updated_at) {
                Ok(changed) => {
                    if changed {
                        orphaned.push(session.id.clone());
                    }
                    settled.push(session);
                }
                Err(error) => eprintln!(
                    "coven daemon: liveness sweep could not reconcile session `{}`: {error:#}",
                    session.id
                ),
            }
        }
        for session in &settled {
            // The same cleanup a normal exit runs. It removes the handle only
            // while this exact registration is still the registered one.
            LiveSessionExitCleanup {
                session_id: session.id.clone(),
                sessions: Arc::downgrade(&self.sessions),
                registration: Arc::clone(&session.registration),
            }
            .mark_exited();
        }
        let mut liveness = self
            .liveness
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for session in settled {
            if liveness
                .get(&session.id)
                .is_some_and(|tracked| Arc::ptr_eq(&tracked.registration, &session.registration))
            {
                liveness.remove(&session.id);
            }
        }
        orphaned
    }

    /// Whether `session`'s registration is still the tracked one and still
    /// missing. A newer registration under the same id resets tracking.
    pub(super) fn still_missing(&self, session: &LostSession) -> bool {
        self.liveness
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&session.id)
            .is_some_and(|tracked| {
                Arc::ptr_eq(&tracked.registration, &session.registration)
                    && tracked.missing_since.is_some()
            })
    }

    /// Stop admitting sessions, remove every owned handle, and explicitly
    /// terminate each process tree. Dropping the handles remains a containment
    /// backstop (notably KILL_ON_JOB_CLOSE on Windows), while this method gives
    /// graceful daemon shutdown a checked, observable cancellation path.
    pub(super) fn shutdown_all(&self) -> Result<()> {
        self.shutdown_all_before(None)
    }

    pub(super) fn shutdown_all_until(&self, deadline: Instant) -> Result<()> {
        self.shutdown_all_before(Some(deadline))
    }

    pub(super) fn shutdown_all_before(&self, outer_deadline: Option<Instant>) -> Result<()> {
        if let Some(worker) = &self.host_worker {
            worker.stop();
        }
        self.shutting_down.store(true, Ordering::Release);
        // No prompt bytes are delivered while an admission remains in this
        // gate. Closing it makes every pre-registration launcher either fail
        // registration and kill its exact tree or finish registering that tree
        // before shutdown drains the live map. This is also the barrier that
        // keeps a detached Unix request thread from losing a locally owned
        // setsid child when the daemon process exits.
        let admission_failure = match outer_deadline {
            Some(deadline) => self.launch_gate.close_and_wait_before(Some(deadline)),
            None => self.launch_gate.close_and_wait(),
        }
        .err();
        let handles = {
            let mut sessions = match self.sessions.lock() {
                Ok(sessions) => sessions,
                Err(poisoned) => poisoned.into_inner(),
            };
            sessions
                .drain()
                .map(|(_, handle)| handle)
                .collect::<Vec<_>>()
        };
        let mut failures = Vec::new();
        if let Some(error) = admission_failure {
            failures.push(format!("{error:#}"));
        }
        for handle in &handles {
            let result = match handle.killer.lock() {
                Ok(mut killer) => killer.signal_shutdown(),
                Err(poisoned) => poisoned.into_inner().signal_shutdown(),
            };
            if let Err(error) = result {
                failures.push(format!("{error:#}"));
            }
        }
        // All trees have been signaled before any wait begins. Share one
        // deadline across the set so shutdown remains bounded instead of
        // multiplying the wait budget by the number of live sessions.
        let quiescence_deadline = Instant::now() + Duration::from_secs(1);
        let quiescence_deadline =
            outer_deadline.map_or(quiescence_deadline, |outer| outer.min(quiescence_deadline));
        for handle in handles {
            let remaining = quiescence_deadline.saturating_duration_since(Instant::now());
            let result = match handle.killer.lock() {
                Ok(mut killer) => killer.wait_for_shutdown_quiescence(remaining),
                Err(poisoned) => poisoned
                    .into_inner()
                    .wait_for_shutdown_quiescence(remaining),
            };
            if let Err(error) = result {
                failures.push(format!("{error:#}"));
            }
            handle.registration.finish_scoped();
        }
        anyhow::ensure!(
            failures.is_empty(),
            "failed to terminate {} live session process tree(s): {}",
            failures.len(),
            failures.join("; ")
        );
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn observer_for_session(
        &self,
        session_id: String,
    ) -> (
        pty_runner::DetachedPtyObserver,
        Arc<LiveSessionRegistration>,
    ) {
        self.observer_for_session_with_writer(session_id, None)
    }

    pub(super) fn observer_for_session_with_writer(
        &self,
        session_id: String,
        writer: Option<crate::maintenance_gate::WriterLease>,
    ) -> (
        pty_runner::DetachedPtyObserver,
        Arc<LiveSessionRegistration>,
    ) {
        let registration = Arc::new(LiveSessionRegistration::new(writer));
        let cleanup = LiveSessionExitCleanup {
            session_id: session_id.clone(),
            sessions: Arc::downgrade(&self.sessions),
            registration: Arc::clone(&registration),
        };
        (
            output_observer_with_cleanup(self.event_writer.clone(), session_id, Some(cleanup)),
            registration,
        )
    }
}

/// When the run `attempt_id` belongs to times out, as an instant, if it has a
/// timeout the store can read.
#[cfg(unix)]
pub(super) fn run_deadline(conn: &rusqlite::Connection, attempt_id: &str) -> Option<Instant> {
    use rusqlite::OptionalExtension;
    let timeout_at: String = conn
        .query_row(
            "SELECT r.timeout_at FROM automation_runs AS r
             JOIN automation_attempts AS a ON a.run_id = r.id
             WHERE a.id = ?1",
            [attempt_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten()?;
    let timeout_at = crate::timestamp::parse_rfc3339(&timeout_at).ok()?;
    let remaining = Duration::try_from(timeout_at - UtcTime::now()).unwrap_or(Duration::ZERO);
    Some(Instant::now() + remaining)
}

pub(super) fn reject_registration_during_shutdown(killer: &mut dyn RuntimeKiller) -> Result<()> {
    const REJECTION: &str = "daemon is shutting down; refusing to register a new live session";
    match killer.kill() {
        Ok(()) => anyhow::bail!(REJECTION),
        Err(error) => anyhow::bail!(
            "{REJECTION}; failed to terminate the rejected session process tree: {error:#}"
        ),
    }
}

/// Claude Code shows a "Do you trust the files in this folder?" dialog the
/// first time it opens an *interactive* session in a directory it hasn't seen.
/// That dialog is NOT governed by `--permission-mode`, so an unattended cave
/// task session launched in a fresh directory stalls on it. (Only the
/// interactive TUI path hits this — `-p`/stream launches skip the trust dialog
/// per `claude --help`.) Pre-seed the trust decision in `~/.claude.json` — the
/// same state the dialog writes on "Yes" — so these sessions start cleanly.
pub(super) fn ensure_claude_trusts_dir(dir: &str) {
    let Some(home) = dirs_next::home_dir() else {
        return;
    };
    ensure_dir_trusted_in_config(&home.join(".claude.json"), dir);
}

/// Core of [`ensure_claude_trusts_dir`], split out so it can be unit-tested
/// against an arbitrary config path. Best-effort: every failure is swallowed
/// so trust-seeding can never block a launch. Only writes when the directory
/// isn't already trusted, to stay off this shared file (Claude Code rewrites
/// it constantly) in the common case.
pub(super) fn ensure_dir_trusted_in_config(config_path: &std::path::Path, dir: &str) {
    // Claude Code keys `projects` by the canonicalized absolute path
    // (e.g. macOS resolves `/tmp/x` to `/private/tmp/x`). Match that so the
    // seeded entry is the one the trust check actually looks up.
    let key = std::fs::canonicalize(dir)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| dir.to_string());

    let mut root: serde_json::Value = std::fs::read_to_string(config_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));

    let already_trusted = root
        .get("projects")
        .and_then(|p| p.get(&key))
        .and_then(|e| e.get("hasTrustDialogAccepted"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if already_trusted {
        return;
    }

    let Some(obj) = root.as_object_mut() else {
        return;
    };
    let Some(projects) = obj
        .entry("projects")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
    else {
        return;
    };
    let Some(entry) = projects
        .entry(key)
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
    else {
        return;
    };
    entry.insert(
        "hasTrustDialogAccepted".to_string(),
        serde_json::Value::Bool(true),
    );

    let Ok(serialized) = serde_json::to_string(&root) else {
        return;
    };
    // Atomic write: a uniquely-named temp in the same dir + rename, mirroring
    // Claude Code's own update strategy so a concurrent writer never sees a
    // half-written config. The temp inherits 0600 so we never widen the
    // permissions of a file that can hold credentials.
    let seq = CLAUDE_JSON_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = config_path.with_file_name(format!(
        ".claude.json.coven-{}-{}.tmp",
        std::process::id(),
        seq
    ));
    if std::fs::write(&tmp, serialized).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if std::fs::rename(&tmp, config_path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub(super) static CLAUDE_JSON_TMP_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

impl SessionRuntime for LiveSessionRuntime {
    fn registration_writer(&self) -> Option<&crate::store::registration::RegistrationWriter> {
        Some(&self.registration)
    }

    fn store_pool(&self) -> Option<&crate::store::pool::StorePool> {
        Some(&self.store_pool)
    }

    fn host_worker(&self) -> Option<&crate::host_sync::Workers> {
        self.host_worker.as_ref()
    }

    fn launch_session(&self, launch: &SessionLaunch) -> Result<()> {
        self.launch_session_inner(launch, None, None, false)
    }

    fn launch_session_with_writer(
        &self,
        launch: &SessionLaunch,
        writer: crate::maintenance_gate::WriterLease,
    ) -> Result<()> {
        self.launch_session_inner(launch, Some(writer), None, false)
    }

    fn launch_adopted_session(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        self.launch_session_inner(launch, writer, Some(ownership_established), false)
    }

    fn launch_contained_adopted_session(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        self.launch_session_inner(launch, writer, Some(ownership_established), true)
    }

    /// The daemon enforces a projection by launching under the runtime
    /// envelope it pins, so it accepts exactly the projections that pin one.
    fn accepts_automation_authority_projection(&self) -> bool {
        true
    }

    /// A scoped read envelope also needs an admitted harness version and
    /// the owner's key, checked as admission will check them.
    fn preflight_authority_launch(
        &self,
        harness: &str,
        envelope: &'static crate::automations::runtime_envelope::RuntimeEnvelope,
    ) -> Result<()> {
        #[cfg(unix)]
        if envelope.service.is_some() {
            anyhow::ensure!(
                harness == envelope.harness,
                crate::api::RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED
            );
            let coven_home = self
                .coven_home
                .as_deref()
                .context("a scoped read launch requires COVEN_HOME")?;
            let program = self.scoped_harness_program(harness)?;
            return crate::automations::scoped_read::admission::preflight(
                coven_home, envelope, &program,
            )
            .map(|_| ())
            .map_err(anyhow::Error::new);
        }
        let _ = harness;
        anyhow::ensure!(
            crate::automations::runtime_envelope::is_launchable(envelope),
            crate::api::RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED
        );
        Ok(())
    }

    fn launch_authorized_contained_adopted_session(
        &self,
        launch: &SessionLaunch,
        authority: Option<
            &crate::automations::authority_projection::AutomationAuthorityConsumerProjection,
        >,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        let unsupported = || anyhow::anyhow!(crate::api::RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED);
        let envelope = match authority {
            None => None,
            Some(_)
                if launch.launch_mode != crate::harness::HarnessLaunchMode::NonInteractive
                    || launch.conversation.is_some()
                    || launch.launch_policy.is_some() =>
            {
                return Err(unsupported());
            }
            // The scoped read envelope never starts from its arguments: only
            // `trusted_launch::prepare` admits it, under the store gate.
            #[cfg(unix)]
            Some(projection)
                if crate::automations::runtime_envelope::by_descriptor_digest(
                    projection.runtime.descriptor_digest.value.as_str(),
                )
                .is_some_and(|envelope| envelope.service.is_some()) =>
            {
                Some(EnvelopeLaunch::Scoped(Box::new(
                    self.prepare_scoped_launch(launch, projection)?,
                )))
            }
            Some(projection) => Some(EnvelopeLaunch::Args(
                crate::automations::runtime_envelope::for_projection(projection, &launch.harness)
                    .ok_or_else(unsupported)?,
            )),
        };
        self.launch_session_with_envelope(
            launch,
            writer,
            Some(ownership_established),
            true,
            envelope,
        )
    }

    fn launch_main_session(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
    ) -> Result<crate::main_session_start::StartupOutcome> {
        self.launch_main_session_observed(launch, Duration::from_secs(30), || {
            self.launch_session_inner(launch, writer, None, false)
        })
    }

    fn live_session_accepts_turn(&self, session_id: &str) -> Result<Option<bool>> {
        let kind = self
            .sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?
            .get(session_id)
            .map(|session| session.kind);
        let mut starts = self
            .main_session_starts
            .lock()
            .map_err(|_| anyhow::anyhow!("main-session startup registry lock poisoned"))?;
        let Some(kind) = kind else {
            starts.remove(session_id);
            return Ok(None);
        };
        Ok(Some(
            !starts.contains_key(session_id) && kind == LiveSessionKind::Stream,
        ))
    }

    fn live_session_is_idle(&self, session_id: &str) -> Result<bool> {
        if self.live_session_accepts_turn(session_id)? != Some(true) {
            return Ok(false);
        }
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?;
        let Some(session) = sessions.get(session_id) else {
            return Ok(false);
        };
        let turns = session
            .registration
            .stream_turns
            .lock()
            .map_err(|_| anyhow::anyhow!("stream turn state lock poisoned"))?;
        Ok(turns.idle())
    }

    fn send_input(&self, session_id: &str, payload: &Value) -> Result<()> {
        LiveSessionRuntime::send_input(self, session_id, payload)
    }

    fn kill_session(&self, session_id: &str) -> Result<()> {
        LiveSessionRuntime::kill_session(self, session_id)
    }

    fn with_session_event_boundary(
        &self,
        session_id: &str,
        kind: &str,
        payload: &Value,
        request_adoption_id: Option<&str>,
        action: &mut dyn FnMut() -> SessionEventBoundaryResult,
    ) -> Option<SessionEventBoundaryResult> {
        let writer = self.event_writer.as_ref()?;
        Some((|| -> SessionEventBoundaryResult {
            match kind {
                "input" => {
                    let reservation = writer
                        .reserve_record(session_id, kind, payload.clone(), request_adoption_id)
                        .map_err(SessionEventBoundaryError::Persistence)?;
                    match action() {
                        Ok(()) => reservation
                            .commit()
                            .map_err(SessionEventBoundaryError::Persistence),
                        Err(error) => {
                            reservation.cancel();
                            Err(error)
                        }
                    }
                }
                "kill" => {
                    let registration = {
                        let sessions = self.sessions.lock().map_err(|_| {
                            SessionEventBoundaryError::Coordination(anyhow::anyhow!(
                                "live session registry lock poisoned"
                            ))
                        })?;
                        sessions
                            .get(session_id)
                            .map(|handle| Arc::clone(&handle.registration))
                            .ok_or_else(|| {
                                SessionEventBoundaryError::Runtime(anyhow::Error::new(
                                    NotLiveError {
                                        session_id: session_id.to_string(),
                                    },
                                ))
                            })?
                    };
                    let _event_order = registration.event_order.lock().map_err(|_| {
                        SessionEventBoundaryError::Coordination(anyhow::anyhow!(
                            "live session event-order lock poisoned"
                        ))
                    })?;
                    action()?;
                    writer
                        .record(session_id, kind, payload.clone())
                        .map_err(SessionEventBoundaryError::Persistence)
                }
                _ => {
                    action()?;
                    writer
                        .record(session_id, kind, payload.clone())
                        .map_err(SessionEventBoundaryError::Persistence)
                }
            }
        })())
    }

    fn record_session_event(
        &self,
        session_id: &str,
        kind: &str,
        payload: &Value,
    ) -> Option<Result<()>> {
        self.event_writer
            .as_ref()
            .map(|writer| writer.record(session_id, kind, payload.clone()))
    }

    fn can_record_session_event(
        &self,
        _session_id: &str,
        _kind: &str,
        payload: &Value,
    ) -> Option<Result<bool>> {
        self.event_writer
            .as_ref()
            .map(|writer| writer.can_record_critical_payload(payload))
    }

    /// Must stay in this trait impl: `api::handle_request_with_runtime` reaches
    /// the runtime through `&dyn SessionRuntime`, so an inherent method of the
    /// same name is unreachable and `GET /health` silently falls back to the
    /// trait's `None` default.
    fn event_writer_health(&self) -> Option<crate::event_writer::EventWriterHealth> {
        self.event_writer
            .as_ref()
            .map(crate::event_writer::EventWriter::health)
    }

    fn adoption_resolution_health(&self) -> Option<crate::adoption_resolution::ResolutionHealth> {
        self.adoption_resolution.clone()
    }
}

impl LiveSessionRuntime {
    pub(super) fn apply_writer_participant(
        command: &mut pty_runner::HarnessCommand,
        writer: Option<&crate::maintenance_gate::WriterLease>,
    ) -> Result<()> {
        if let Some(writer) = writer {
            command.set_environment_override(
                crate::maintenance_gate::MAINTENANCE_PARTICIPANT_ENV,
                Some(writer.participant_capability()?),
            );
        }
        Ok(())
    }

    pub(super) fn launch_main_session_observed(
        &self,
        launch: &SessionLaunch,
        startup_budget: Duration,
        execute: impl FnOnce() -> Result<()>,
    ) -> Result<crate::main_session_start::StartupOutcome> {
        use crate::main_session_start::{StartupMonitor, StartupOutcome};
        anyhow::ensure!(
            crate::main_session_start::supports_harness(&launch.harness),
            "main-session startup observation requires Claude or Codex"
        );
        let (monitor, receiver) = StartupMonitor::with_budget(&launch.harness, startup_budget);
        {
            let mut starts = self
                .main_session_starts
                .lock()
                .map_err(|_| anyhow::anyhow!("main-session startup registry lock poisoned"))?;
            anyhow::ensure!(
                !starts.contains_key(&launch.id),
                "main-session launch already pending"
            );
            starts.insert(launch.id.clone(), Arc::clone(&monitor));
        }
        // Both initial prompt delivery and this readiness wait use the same
        // deadline. Prompt writers own their input handles independently, so a
        // failed kill can return retained ownership without wedging this thread.
        let launched = execute();
        let mut outcome = match launched {
            Ok(()) => receiver
                .recv_timeout(monitor.remaining())
                .context(
                    "harness did not report its conversation identity within the startup budget",
                )
                .and_then(|outcome| outcome.map_err(anyhow::Error::msg)),
            Err(error) => {
                if error
                    .downcast_ref::<RuntimeOwnershipRetainedError>()
                    .is_some()
                {
                    return Err(error);
                }
                recover_startup_after_launch_error(
                    error,
                    || receiver.recv_timeout(monitor.remaining()).ok(),
                    || receiver.try_recv().ok(),
                )
            }
        };
        if monitor.timed_out() {
            outcome = Err(anyhow::anyhow!(
                "harness exceeded main-session startup budget"
            ));
        }
        if !matches!(outcome, Ok(StartupOutcome::Ready(_))) {
            if let Err(error) = self.kill_session(&launch.id) {
                if error.downcast_ref::<NotLiveError>().is_none() {
                    return Err(anyhow::Error::new(RuntimeOwnershipRetainedError));
                }
            }
        }
        self.main_session_starts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&launch.id);
        outcome
    }

    pub(super) fn launch_session_inner(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: Option<&mut dyn FnMut() -> Result<()>>,
        strict_containment: bool,
    ) -> Result<()> {
        self.launch_session_with_envelope(
            launch,
            writer,
            ownership_established,
            strict_containment,
            None,
        )
    }

    /// Launches `launch`, under `envelope` when Runtime Authority pins one.
    /// An envelope launch is built from the envelope alone and runs strictly
    /// contained, with stderr wrapped as stream events, so its whole output is
    /// the harness's event stream.
    pub(super) fn launch_session_with_envelope(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: Option<&mut dyn FnMut() -> Result<()>>,
        strict_containment: bool,
        envelope: Option<EnvelopeLaunch>,
    ) -> Result<()> {
        anyhow::ensure!(
            envelope.is_none() || strict_containment,
            "a Runtime Authority envelope launch must be strictly contained"
        );
        if let Some(EnvelopeLaunch::Args(envelope)) = &envelope {
            // A scoped read envelope's arguments name a service only an
            // admitted launch provides.
            anyhow::ensure!(
                envelope.service.is_none(),
                crate::api::RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED
            );
        }
        let enveloped = envelope.is_some();
        if self.shutting_down.load(Ordering::Acquire) {
            self.record_no_process_receipt(launch, strict_containment)?;
            return Err(anyhow::Error::new(
                crate::api::RuntimeLaunchAdmissionClosedError,
            ));
        }
        let familiar_ctx = match (&self.coven_home, launch.familiar_id.as_deref()) {
            (Some(home), familiar_id) => {
                crate::familiar_identity::resolve_optional(home, familiar_id)?
            }
            (None, Some(familiar_id)) => {
                anyhow::bail!("cannot resolve familiar `{familiar_id}` without COVEN_HOME")
            }
            (None, None) => None,
        };
        let launch_options = crate::harness::HarnessLaunchOptions {
            model: launch.model.as_deref(),
            launch_policy: launch.launch_policy.as_ref(),
            ..Default::default()
        };
        #[cfg(unix)]
        let mut scoped = None;
        let mut command = if let Some(envelope) = envelope {
            match envelope {
                EnvelopeLaunch::Args(envelope) => pty_runner::build_envelope_harness_command(
                    &launch.harness,
                    envelope.args,
                    &launch.prompt,
                    Path::new(&launch.cwd),
                    familiar_ctx.as_ref(),
                    launch.model.as_deref(),
                )?,
                #[cfg(unix)]
                EnvelopeLaunch::Scoped(prepared) => {
                    // Its environment is exactly the envelope's: no writer
                    // capability joins it.
                    anyhow::ensure!(
                        writer.is_none(),
                        "a scoped read launch takes no maintenance writer"
                    );
                    let command = pty_runner::build_scoped_harness_command(
                        &launch.harness,
                        &prepared,
                        &launch.prompt,
                        familiar_ctx.as_ref(),
                        launch.model.as_deref(),
                    )?;
                    scoped = Some(*prepared);
                    command
                }
            }
        } else if launch.harness == "codex"
            && launch.launch_mode == crate::harness::HarnessLaunchMode::NonInteractive
        {
            pty_runner::build_piped_harness_command_with_conversation(
                &launch.harness,
                &launch.prompt,
                Path::new(&launch.cwd),
                launch.launch_mode,
                launch.conversation.as_ref(),
                familiar_ctx.as_ref(),
                launch_options,
            )?
        } else {
            pty_runner::build_harness_command_with_conversation(
                &launch.harness,
                &launch.prompt,
                Path::new(&launch.cwd),
                launch.launch_mode,
                launch.conversation.as_ref(),
                familiar_ctx.as_ref(),
                launch_options,
            )?
        };
        if strict_containment {
            let coven_home = self
                .coven_home
                .as_deref()
                .context("strict automation containment requires COVEN_HOME")?;
            let receipt_path =
                crate::automations::runner::containment_receipt_path(coven_home, &launch.id);
            let receipt_dir = receipt_path
                .parent()
                .context("automation containment receipt path has no parent")?;
            std::fs::create_dir_all(receipt_dir).with_context(|| {
                format!(
                    "failed creating automation containment receipt directory `{}`",
                    receipt_dir.display()
                )
            })?;
            match std::fs::remove_file(&receipt_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "failed resetting automation containment receipt `{}`",
                            receipt_path.display()
                        )
                    });
                }
            }
            command.set_environment_override(
                pty_runner::CONTAINMENT_RECEIPT_ENV,
                Some(receipt_path.to_string_lossy().into_owned()),
            );
        }
        Self::apply_writer_participant(&mut command, writer.as_ref())?;
        self.launch_prepared_session_holding(
            launch,
            writer,
            command,
            ownership_established,
            strict_containment,
            enveloped,
            #[cfg(unix)]
            scoped,
        )
    }

    #[cfg(test)]
    pub(super) fn launch_prepared_session(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        command: pty_runner::HarnessCommand,
        ownership_established: Option<&mut dyn FnMut() -> Result<()>>,
        strict_containment: bool,
        wrap_stderr: bool,
    ) -> Result<()> {
        self.launch_prepared_session_holding(
            launch,
            writer,
            command,
            ownership_established,
            strict_containment,
            wrap_stderr,
            #[cfg(unix)]
            None,
        )
    }

    /// [`Self::launch_prepared_session`], with the registration owning a
    /// scoped read launch's `scoped` admitted launch.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn launch_prepared_session_holding(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        command: pty_runner::HarnessCommand,
        mut ownership_established: Option<&mut dyn FnMut() -> Result<()>>,
        strict_containment: bool,
        wrap_stderr: bool,
        #[cfg(unix)] scoped: Option<crate::automations::scoped_read::admission::Prepared>,
    ) -> Result<()> {
        let (observer, registration) =
            self.observer_for_session_with_writer(launch.id.clone(), writer);
        // From here the registration owns the scoped launch: the session's
        // exit, kill or shutdown finishes it, and a launch that fails before
        // then drops it, which closes the channel and removes the folder.
        #[cfg(unix)]
        if let Some(prepared) = scoped {
            registration.hold_scoped(prepared);
        }
        let startup = self
            .main_session_starts
            .lock()
            .map_err(|_| anyhow::anyhow!("main-session startup registry lock poisoned"))?
            .get(&launch.id)
            .cloned();
        let status_observer = startup.as_ref().map(|monitor| monitor.status_observer());
        let status_observer = if launch.launch_mode == crate::harness::HarnessLaunchMode::Stream {
            Some(registration.stream_status_observer(status_observer))
        } else {
            status_observer
        };
        let observer = Some(match startup.as_ref() {
            Some(monitor) => monitor.observe_exit(observer),
            None => observer,
        });
        // Hold admission from before the OS spawn until the exact process-tree
        // handle is in the live registry. Shutdown closes and drains this gate,
        // so a detached request handler cannot lose a pre-registration Unix
        // process group when the daemon exits.
        let launch_admission = match self.begin_launch() {
            Ok(admission) => admission,
            Err(error)
                if error
                    .downcast_ref::<crate::api::RuntimeLaunchAdmissionClosedError>()
                    .is_some() =>
            {
                self.record_no_process_receipt(launch, strict_containment)?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };

        if launch.launch_mode == crate::harness::HarnessLaunchMode::Stream {
            // Defense in depth: only allow Stream mode for harnesses that
            // actually have a stream-json entrypoint. Without this check
            // the chat's local gating could be bypassed by another client
            // requesting Stream for, say, codex — the daemon would then
            // JSON-wrap stdin into a one-shot `codex exec` process that
            // doesn't understand it.
            if !crate::harness::harness_supports_stream_mode(&launch.harness) {
                anyhow::bail!(
                    "harness `{}` does not support stream-mode launches; use launchMode `nonInteractive` instead",
                    launch.harness
                );
            }
            let stream_protocol = crate::harness::declared_stream_protocol(&launch.harness);
            let edit_turn = matches!(
                launch.launch_policy,
                Some(crate::harness::LaunchPolicy::AntigravityEditTurn)
            );
            if edit_turn {
                anyhow::ensure!(
                    launch.harness == "agy"
                        && launch.stream_text
                        && !strict_containment
                        && !launch.prompt.trim().is_empty()
                        && launch.cwd == launch.project_root
                        && stream_protocol == crate::harness::StreamProtocol::AgyStreamJson,
                    "Expected one Antigravity project edit"
                );
            }
            let (piped, _provisional_killer) = launch_admission.spawn_owned(|publish| {
                let piped = pty_runner::spawn_piped_stream_session(
                    &command,
                    observer,
                    status_observer,
                    stream_protocol,
                    launch.stream_text
                        && matches!(launch.harness.as_str(), "claude" | "agy")
                        && !strict_containment,
                )?;
                let killer: Box<dyn RuntimeKiller> = Box::new(piped.cancellation_handle());
                publish(killer)?;
                Ok(piped)
            })?;
            let activation = piped.activate(|input, process_tree| {
                self.register_kind_with_registration(
                    launch.id.clone(),
                    if edit_turn {
                        LiveSessionKind::EditTurn
                    } else {
                        LiveSessionKind::Stream
                    },
                    input,
                    Box::new(process_tree),
                    registration,
                )?;
                launch_admission.release();
                publish_established_runtime_ownership(&mut ownership_established)?;
                anyhow::ensure!(
                    !startup.as_ref().is_some_and(|monitor| monitor.timed_out()),
                    "harness exceeded main-session startup budget before prompt delivery"
                );
                Ok(())
            });
            self.classify_piped_activation_result(activation)?;
            // Cancellation registration and adopted `running` publication
            // both precede the first stream-json user message. A child that
            // stops reading can still block this per-session input lock, but
            // daemon shutdown or /kill owns an independent strict process-tree
            // handle and can interrupt the write without waiting for that lock.
            self.deliver_initial_stream_prompt(launch)?;
            return Ok(());
        }

        // Noninteractive Codex is a machine-owned one-shot on every platform:
        // ordinary pipes carry its complete prompt on stdin and keep argv
        // bounded. Windows additionally routes every noninteractive harness
        // here because ConPTY can terminate those children immediately.
        if launch.launch_mode == crate::harness::HarnessLaunchMode::NonInteractive
            && (strict_containment || cfg!(windows) || launch.harness == "codex")
        {
            let (piped, _provisional_killer) = launch_admission.spawn_owned(|publish| {
                let piped = pty_runner::spawn_piped_with_status_observer(
                    &command,
                    observer,
                    wrap_stderr,
                    status_observer,
                )?;
                let killer: Box<dyn RuntimeKiller> = Box::new(piped.cancellation_handle());
                publish(killer)?;
                Ok(piped)
            })?;
            let register = |input, process_tree| {
                self.register_kind_with_registration(
                    launch.id.clone(),
                    LiveSessionKind::Pty,
                    input,
                    Box::new(process_tree),
                    registration,
                )?;
                launch_admission.release();
                publish_established_runtime_ownership(&mut ownership_established)?;
                anyhow::ensure!(
                    !startup.as_ref().is_some_and(|monitor| monitor.timed_out()),
                    "harness exceeded main-session startup budget before prompt delivery"
                );
                Ok(())
            };
            let activation = match startup.as_ref() {
                Some(monitor) => piped.activate_with_prompt_timeout(monitor.remaining(), register),
                None => piped.activate(register),
            };
            return self.classify_piped_activation_result(activation);
        }

        // Interactive claude launches hit the workspace trust dialog (not
        // covered by `--permission-mode`); pre-trust the cwd so unattended
        // task sessions don't stall on it. No-op for other harnesses and for
        // `-p`/stream modes, which skip the dialog.
        if launch.harness == "claude"
            && launch.launch_mode == crate::harness::HarnessLaunchMode::Interactive
        {
            ensure_claude_trusts_dir(&launch.cwd);
        }

        let (input, provisional_killer) = launch_admission.spawn_owned(|publish| {
            // Arm before spawn, even when the child exits immediately.
            #[cfg(windows)]
            let drained = super::windows_pty_stop::arm(&registration)?;
            let detached = pty_runner::spawn_detached_with_observer(&command, observer)?;
            let killer: Box<dyn RuntimeKiller> = Box::new(DetachedPtyKiller {
                killer: detached.killer,
                process_id: detached.process_id,
            });
            #[cfg(windows)]
            let killer = super::windows_pty_stop::wrap(killer, drained);
            publish(killer)?;
            Ok(detached.input)
        })?;
        self.register_kind_with_registration(
            launch.id.clone(),
            LiveSessionKind::Pty,
            input,
            Box::new(provisional_killer),
            registration,
        )?;
        launch_admission.release();
        publish_established_runtime_ownership(&mut ownership_established)
    }

    pub(super) fn record_no_process_receipt(
        &self,
        launch: &SessionLaunch,
        strict_containment: bool,
    ) -> Result<()> {
        if !strict_containment {
            return Ok(());
        }
        let coven_home = self
            .coven_home
            .as_deref()
            .context("strict automation containment requires COVEN_HOME")?;
        let receipt_path =
            crate::automations::runner::containment_receipt_path(coven_home, &launch.id);
        let receipt_dir = receipt_path
            .parent()
            .context("automation containment receipt path has no parent")?;
        std::fs::create_dir_all(receipt_dir).with_context(|| {
            format!(
                "failed creating automation containment receipt directory `{}`",
                receipt_dir.display()
            )
        })?;
        crate::pty_runner::write_containment_receipt(
            &receipt_path,
            crate::pty_runner::CONTAINMENT_NO_PROCESS_RECEIPT,
        )
        .with_context(|| {
            format!(
                "failed recording no-process automation containment receipt `{}`",
                receipt_path.display()
            )
        })
    }

    pub(super) fn write_initial_stream_prompt_bounded(
        &self,
        launch: &SessionLaunch,
        budget: Duration,
    ) -> Result<()> {
        let (input, edit_turn) = {
            let sessions = self
                .sessions
                .lock()
                .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?;
            let session = sessions.get(&launch.id).ok_or_else(|| {
                anyhow::Error::new(NotLiveError {
                    session_id: launch.id.clone(),
                })
            })?;
            anyhow::ensure!(
                matches!(
                    session.kind,
                    LiveSessionKind::Stream | LiveSessionKind::EditTurn
                ),
                "initial stream prompt requires a stream process"
            );
            session
                .registration
                .stream_turns
                .lock()
                .map_err(|_| anyhow::anyhow!("stream turn state lock poisoned"))?
                .begin();
            (
                Arc::clone(&session.input),
                session.kind == LiveSessionKind::EditTurn,
            )
        };
        let prompt = launch.prompt.clone();
        let (completed_tx, completed_rx) = std::sync::mpsc::sync_channel(1);
        let writer = std::thread::Builder::new()
            .name("coven-main-prompt".into())
            .spawn(move || {
                let result = input
                    .lock()
                    .map_err(|_| anyhow::anyhow!("live session input lock poisoned"))
                    .and_then(|mut input| {
                        if edit_turn {
                            // EOF after the approved message, even if the write fails.
                            let mut once =
                                std::mem::replace(&mut *input, Box::new(std::io::sink()));
                            write_stream_message(once.as_mut(), &prompt)
                        } else {
                            write_stream_message(input.as_mut(), &prompt)
                        }
                    });
                let _ = completed_tx.send(result);
            })
            .context("failed to start bounded main-session prompt delivery")?;
        match completed_rx.recv_timeout(budget) {
            Ok(result) => {
                writer
                    .join()
                    .map_err(|_| anyhow::anyhow!("main-session prompt writer panicked"))?;
                result
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // The worker owns its writer. Caller cleanup uses the separate
                // killer; if that fails, the registered handles remain usable.
                drop(writer);
                anyhow::bail!(
                    "harness exceeded main-session startup budget during initial prompt delivery"
                )
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = writer.join();
                anyhow::bail!("main-session prompt writer stopped without reporting delivery")
            }
        }
    }

    pub(super) fn deliver_initial_stream_prompt(&self, launch: &SessionLaunch) -> Result<()> {
        if launch.prompt.is_empty() {
            return Ok(());
        }
        let startup = self
            .main_session_starts
            .lock()
            .map_err(|_| anyhow::anyhow!("main-session startup registry lock poisoned"))?
            .get(&launch.id)
            .cloned();
        let delivery = match startup {
            Some(monitor) => self.write_initial_stream_prompt_bounded(launch, monitor.remaining()),
            None if matches!(
                launch.launch_policy,
                Some(crate::harness::LaunchPolicy::AntigravityEditTurn)
            ) =>
            {
                self.write_initial_stream_prompt_bounded(launch, Duration::from_secs(30))
            }
            None => SessionRuntime::send_input(
                self,
                &launch.id,
                &json!({ "data": launch.prompt.as_str() }),
            ),
        };
        if let Err(error) = delivery {
            let cleanup = SessionRuntime::kill_session(self, &launch.id);
            let primary = error.context(format!(
                "stream-mode launch of `{}` failed: child closed stdin before the initial message landed (auth/setup error?)",
                launch.harness
            ));
            return match cleanup {
                Err(_cleanup) if self.runtime_ownership_retained_or_ambiguous(&launch.id) => {
                    Err(anyhow::Error::new(RuntimeOwnershipRetainedError))
                }
                Err(cleanup) => Err(anyhow::anyhow!(
                    "{primary:#}; failed to terminate the rejected stream launch: {cleanup:#}"
                )
                .context(InitialStreamPromptDeliveryFailed)),
                Ok(()) => Err(primary.context(InitialStreamPromptDeliveryFailed)),
            };
        }
        Ok(())
    }

    pub(super) fn runtime_ownership_retained_or_ambiguous(&self, session_id: &str) -> bool {
        match self.sessions.lock() {
            Ok(sessions) => sessions.contains_key(session_id),
            Err(_) => true,
        }
    }

    pub(super) fn classify_piped_activation_result(&self, activation: Result<()>) -> Result<()> {
        match activation {
            Err(error)
                if error
                    .downcast_ref::<pty_runner::PipedLaunchCleanupRetainedError>()
                    .is_some() =>
            {
                Err(anyhow::Error::new(RuntimeOwnershipRetainedError))
            }
            result => result,
        }
    }

    pub(super) fn send_input(&self, session_id: &str, payload: &Value) -> Result<()> {
        let data = payload
            .get("data")
            .and_then(Value::as_str)
            .context("input payload requires string field `data`")?;
        // Look up the per-session input writer under the map lock, then
        // drop the map lock BEFORE blocking on the actual write. A
        // stream-mode child that's stopped reading stdin can stall the
        // write indefinitely; holding the global map lock during that
        // would wedge every other session op (including a concurrent
        // /kill that wants to recover from exactly this state).
        let (kind, input, registration) = {
            let sessions = self
                .sessions
                .lock()
                .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?;
            let session = sessions.get(session_id).ok_or_else(|| {
                anyhow::Error::new(NotLiveError {
                    session_id: session_id.to_string(),
                })
            })?;
            (
                session.kind,
                Arc::clone(&session.input),
                Arc::clone(&session.registration),
            )
        };
        let mut input = input
            .lock()
            .map_err(|_| anyhow::anyhow!("live session input lock poisoned"))?;
        match kind {
            LiveSessionKind::Pty => {
                input
                    .write_all(data.as_bytes())
                    .context("failed to write input to live session")?;
                #[cfg(all(test, unix))]
                crate::adoption_resolution::faults::pause(
                    crate::adoption_resolution::faults::FaultBoundary::DuringInputDelivery,
                );
                input
                    .flush()
                    .context("failed to flush live session input")?;
            }
            LiveSessionKind::EditTurn => return Err(EditTurnClosed.into()),
            LiveSessionKind::Stream => {
                // Reserve before writing: the child may return a result before
                // the write call returns. Failed writes leave idleness unknown.
                registration
                    .stream_turns
                    .lock()
                    .map_err(|_| anyhow::anyhow!("stream turn state lock poisoned"))?
                    .begin();
                write_stream_message(input.as_mut(), data)?;
            }
        }
        Ok(())
    }

    pub(super) fn kill_session(&self, session_id: &str) -> Result<()> {
        // Remove the handle under the map lock, then drop the map lock
        // before doing the actual kill. The killer is in its own
        // `Arc<Mutex>` so a concurrent `send_input` that's blocked on a
        // hung write can't prevent us from issuing the kill.
        let handle = {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?;
            sessions.remove(session_id).ok_or_else(|| {
                anyhow::Error::new(NotLiveError {
                    session_id: session_id.to_string(),
                })
            })?
        };
        let kill_result = {
            let mut killer = handle
                .killer
                .lock()
                .map_err(|_| anyhow::anyhow!("live session killer lock poisoned"))?;
            killer.kill()
        };
        if let Err(error) = kill_result {
            // A quiescence timeout does not prove the strict owner is safe to
            // discard. Retain the exact input/killer handle for a retry unless
            // the exit callback already proved the process gone or daemon
            // shutdown has taken over containment.
            if !handle.registration.exited.load(Ordering::Acquire)
                && !self.shutting_down.load(Ordering::Acquire)
            {
                let mut sessions = self
                    .sessions
                    .lock()
                    .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?;
                if !handle.registration.exited.load(Ordering::Acquire)
                    && !self.shutting_down.load(Ordering::Acquire)
                    && !sessions.contains_key(session_id)
                {
                    sessions.insert(session_id.to_string(), handle);
                }
            }
            return Err(error);
        }
        handle.registration.finish_scoped();
        Ok(())
    }
}

pub(super) fn publish_established_runtime_ownership(
    ownership_established: &mut Option<&mut dyn FnMut() -> Result<()>>,
) -> Result<()> {
    match ownership_established.take() {
        Some(publish) => publish(),
        None => Ok(()),
    }
}

impl Drop for LiveSessionRuntime {
    fn drop(&mut self) {
        if self.shutting_down.load(Ordering::Acquire) {
            // An explicit shutdown has already spent its shared allowance.
            // Retry exact-tree signals/backstops with ZERO wait budget; never
            // renew admission/quiescence waits during error-path unwinding.
            let _ = self.shutdown_all_until(Instant::now());
        } else {
            let _ = self.shutdown_all();
        }
    }
}

/// Wrap raw user text in claude's stream-json user-message envelope and
/// write it to `input`, followed by a newline so the child reads it
/// immediately. Used by both the launch-time initial message and by the
/// per-turn `send_input` path.
pub(super) fn write_stream_message(input: &mut dyn Write, text: &str) -> Result<()> {
    let envelope = json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [
                {"type": "text", "text": text}
            ]
        }
    });
    let mut line =
        serde_json::to_string(&envelope).context("failed to encode stream-json user envelope")?;
    line.push('\n');
    input
        .write_all(line.as_bytes())
        .context("failed to write stream-json message to live session")?;
    input
        .flush()
        .context("failed to flush stream-json message to live session")?;
    Ok(())
}

impl RuntimeKiller for pty_runner::StrictChildProcessTree {
    fn kill(&mut self) -> Result<()> {
        self.terminate_tree()
            .context("failed to terminate contained piped harness process tree")
    }
}

impl RuntimeKiller for pty_runner::SharedStrictChildProcessTree {
    fn kill(&mut self) -> Result<()> {
        self.terminate_and_wait(Duration::from_secs(1))
            .context("failed to terminate and quiesce contained piped harness process tree")
    }

    fn signal_shutdown(&mut self) -> Result<()> {
        self.terminate_tree()
            .context("failed to terminate contained piped harness process tree")
    }

    fn wait_for_shutdown_quiescence(&mut self, timeout: Duration) -> Result<()> {
        pty_runner::SharedStrictChildProcessTree::wait_for_shutdown_quiescence(self, timeout)
            .context("contained piped harness process tree did not finish shutdown cleanup")
    }

    fn process_group(&self) -> Option<u32> {
        pty_runner::SharedStrictChildProcessTree::process_group(self)
    }
}

impl RuntimeKiller for Box<dyn portable_pty::ChildKiller + Send + Sync> {
    fn kill(&mut self) -> Result<()> {
        self.as_mut().kill().context("failed to kill live session")
    }
}

/// A detached PTY session's killer plus its root pid. The PTY spawn makes the
/// root a session leader, so on Unix that pid is also the process group.
pub(super) struct DetachedPtyKiller {
    pub(super) killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    pub(super) process_id: Option<u32>,
}

impl RuntimeKiller for DetachedPtyKiller {
    fn kill(&mut self) -> Result<()> {
        self.killer.kill()
    }

    fn process_group(&self) -> Option<u32> {
        if cfg!(unix) {
            self.process_id
        } else {
            None
        }
    }
}

#[cfg(test)]
pub(super) fn output_observer(
    coven_home: PathBuf,
    session_id: String,
) -> pty_runner::DetachedPtyObserver {
    let writer =
        crate::event_writer::EventWriter::start(coven_home).expect("test event writer must start");
    output_observer_with_cleanup(Some(writer), session_id, None)
}

pub(super) fn output_observer_with_cleanup(
    writer: Option<crate::event_writer::EventWriter>,
    session_id: String,
    cleanup: Option<LiveSessionExitCleanup>,
) -> pty_runner::DetachedPtyObserver {
    let output_writer = writer.clone();
    let output_session_id = session_id.clone();
    let exit_writer = writer;
    let exit_session_id = session_id;
    // The piped runner drains stdout and stderr independently.  Serialize the
    // final output submission with exit so a late stderr callback cannot add a
    // newly accepted output event after the exit barrier has committed.
    let event_closed = Arc::new(Mutex::new(false));
    let output_closed = Arc::clone(&event_closed);
    let exit_closed = event_closed;
    // UTF-8 boundary safety is enforced by `drain_detached_output` in
    // pty_runner per-source (separate buffers for stdout and stderr in
    // stream mode), so each chunk we receive here is already valid
    // UTF-8. We just decode and record. Lossy decode is a defensive
    // fallback that should never trigger.
    pty_runner::DetachedPtyObserver {
        on_output: Box::new(move |chunk| {
            if chunk.is_empty() {
                return;
            }
            let text = String::from_utf8(chunk)
                .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
            let closed = output_closed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *closed {
                eprintln!(
                    "coven daemon: discarded output observed after exit barrier for a session"
                );
                return;
            }
            if let Some(writer) = output_writer.as_ref() {
                match writer.record_output(&output_session_id, text) {
                    Ok(true) => {}
                    Ok(false) => eprintln!(
                        "coven daemon: event writer is pressured; raw output was rejected"
                    ),
                    Err(error) => eprintln!(
                        "coven daemon: event writer failed while recording output: {error:#}"
                    ),
                }
            }
        }),
        on_exit: Box::new(move |result| {
            let mut closed = exit_closed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *closed = true;
            let registration = cleanup
                .as_ref()
                .map(|cleanup| Arc::clone(&cleanup.registration));
            // Output is closed under the observer lock. Signal before taking
            // event_order because Stop holds it until the kill record commits.
            #[cfg(any(windows, test))]
            if let Some(tx) = registration.as_ref().and_then(|r| r.pty_drained.get()) {
                let _ = tx.send(());
            }
            let _event_order = registration.as_ref().map(|registration| {
                registration
                    .event_order
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            });
            if let Some(cleanup) = cleanup {
                cleanup.mark_exited();
            }
            if let Some(writer) = exit_writer.as_ref() {
                if let Err(error) = writer.record_exit(&exit_session_id, result) {
                    eprintln!("coven daemon: failed to persist exit: {error:#}");
                }
            }
            drop(closed);
        }),
    }
}

#[cfg(test)]
pub(super) fn record_session_exit(
    coven_home: &Path,
    session_id: &str,
    result: pty_runner::PtyRunResult,
) -> Result<()> {
    crate::event_writer::EventWriter::start(coven_home.to_path_buf())?
        .record_exit(session_id, result)
}

#[cfg(test)]
pub(super) fn record_session_event(
    coven_home: &Path,
    session_id: &str,
    kind: &str,
    payload: Value,
) -> Result<()> {
    crate::event_writer::EventWriter::start(coven_home.to_path_buf())?
        .record(session_id, kind, payload)
}
