//! Windows job termination can return before ConPTY finishes delivering output.
use super::{LiveSessionRegistration, RuntimeKiller};
use anyhow::{Context, Result};
use std::sync::mpsc;
use std::time::Duration;

pub(super) fn arm(registration: &LiveSessionRegistration) -> Result<mpsc::Receiver<()>> {
    let (tx, rx) = mpsc::channel();
    registration
        .pty_drained
        .set(tx)
        .map_err(|_| anyhow::anyhow!("PTY drain already armed"))?;
    Ok(rx)
}

struct PtyStop {
    killer: Option<Box<dyn RuntimeKiller>>,
    drained: Option<mpsc::Receiver<()>>,
}

pub(super) fn wrap(
    killer: Box<dyn RuntimeKiller>,
    drained: mpsc::Receiver<()>,
) -> Box<dyn RuntimeKiller> {
    Box::new(PtyStop {
        killer: Some(killer),
        drained: Some(drained),
    })
}

impl RuntimeKiller for PtyStop {
    fn kill(&mut self) -> Result<()> {
        self.signal_shutdown()?;
        if let Some(drained) = &self.drained {
            // Match the piped Stop budget. A retry can still receive a late
            // completion without terminating the same job a second time.
            drained
                .recv_timeout(Duration::from_secs(1))
                .context("Windows PTY output did not finish draining after Stop")?;
            self.drained = None;
        }
        Ok(())
    }

    // Daemon shutdown signals every session without waiting serially.
    fn signal_shutdown(&mut self) -> Result<()> {
        if let Some(killer) = self.killer.as_mut() {
            killer.signal_shutdown()?;
            self.killer = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn windows_pty_stop_persists_the_final_chunk_before_kill_then_exit() -> Result<()> {
        use super::super::{LiveSessionKind, LiveSessionRuntime};
        use crate::session_launch::{new_session_record, NewSessionParams};

        struct Signal(mpsc::Sender<()>);
        impl RuntimeKiller for Signal {
            fn kill(&mut self) -> Result<()> {
                self.0.send(())?;
                Ok(())
            }
        }

        let home = tempfile::tempdir()?;
        let db = home.path().join(crate::STORE_FILE_NAME);
        let id = "draining-session";
        let session = new_session_record(NewSessionParams {
            id: id.into(),
            project_root: home.path().display().to_string(),
            harness: "codex".into(),
            title: "Interactive".into(),
            status: "running".into(),
            now: "2026-04-27T07:00:00Z".into(),
            conversation_id: None,
            familiar_id: None,
            execution_binding: None,
            labels: vec![],
            visibility: None,
        });
        crate::store::insert_session(&crate::store::open_store(&db)?, &session)?;
        let runtime = LiveSessionRuntime::with_coven_home(home.path().to_owned());
        let (mut observer, registration) = runtime.observer_for_session(id.into());
        let (tx, rx) = mpsc::channel();
        runtime.register_kind_with_registration(
            id.into(),
            LiveSessionKind::Pty,
            Box::new(std::io::sink()),
            wrap(Box::new(Signal(tx)), arm(&registration)?),
            registration,
        )?;

        // Model ConPTY flushing only after job termination. Stop holds the
        // event-order lock, so signaling from after the exit callback would
        // deadlock until the drain deadline.
        let reader = std::thread::spawn(move || {
            rx.recv_timeout(Duration::from_secs(30))
                .expect("Stop signal");
            (observer.on_output)(b"last bytes".to_vec());
            (observer.on_exit)(crate::pty_runner::PtyRunResult {
                status: "failed",
                exit_code: None,
            });
        });
        let response = crate::api::handle_request_with_runtime(
            "POST",
            "/sessions/draining-session/kill",
            home.path(),
            None,
            None,
            &runtime,
        );
        reader.join().unwrap();
        assert_eq!(response?.status, 202);
        let conn = crate::store::open_store(&db)?;
        let events = crate::store::list_events(&conn, id)?;
        assert_eq!(
            events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            ["output", "kill", "exit"]
        );
        let payload: serde_json::Value = serde_json::from_str(&events[0].payload_json)?;
        assert_eq!(payload["data"], "last bytes");
        assert_eq!(
            crate::store::get_session(&conn, id)?.unwrap().status,
            "killed"
        );
        Ok(())
    }

    struct Terminate(Arc<Mutex<Vec<&'static str>>>);

    impl RuntimeKiller for Terminate {
        fn kill(&mut self) -> Result<()> {
            self.0.lock().unwrap().push("signal");
            Ok(())
        }
    }

    #[test]
    fn windows_pty_stop_preserves_late_output_and_retries_only_the_wait() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::channel();
        let mut stop = wrap(Box::new(Terminate(events.clone())), rx);
        // Deliberately withhold the final output callback past the deadline.
        let error = stop.kill().unwrap_err();
        assert_eq!(
            error.downcast_ref::<mpsc::RecvTimeoutError>(),
            Some(&mpsc::RecvTimeoutError::Timeout)
        );
        events.lock().unwrap().push("last output");
        tx.send(()).unwrap();
        stop.kill().unwrap();
        events.lock().unwrap().push("kill");
        assert_eq!(*events.lock().unwrap(), ["signal", "last output", "kill"]);
    }

    #[test]
    fn windows_pty_stop_rejects_a_disconnected_reader_but_shutdown_only_signals() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::channel();
        let mut stop = wrap(Box::new(Terminate(events.clone())), rx);
        drop(tx);
        stop.signal_shutdown().unwrap();
        let error = stop.kill().unwrap_err();
        assert_eq!(
            error.downcast_ref::<mpsc::RecvTimeoutError>(),
            Some(&mpsc::RecvTimeoutError::Disconnected)
        );
        assert_eq!(*events.lock().unwrap(), ["signal"]);
    }
}
