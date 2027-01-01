use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const MAX_LOG_BYTES: usize = 16 * 1024;

pub fn capture_startup_checkpoints(home: &Path) -> String {
    let home = home.to_path_buf();
    capture_with_reader(
        move || read_startup_checkpoints(&home),
        Duration::from_secs(1),
    )
}

fn capture_with_reader(
    read: impl FnOnce() -> io::Result<String> + Send + 'static,
    timeout: Duration,
) -> String {
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return "startup diagnostics unavailable: reader deadline overflowed".to_owned();
    };
    let (finished_tx, finished_rx) = mpsc::sync_channel(1);
    if let Err(error) = std::thread::Builder::new()
        .name("coven-test-startup-log".to_owned())
        .spawn(move || {
            let _ = finished_tx.send(read());
        })
    {
        return format!("startup diagnostics reader unavailable: {:?}", error.kind());
    }
    match finished_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Ok(captured)) => captured,
        Ok(Err(error)) => format!("startup diagnostics unavailable: {:?}", error.kind()),
        Err(mpsc::RecvTimeoutError::Timeout) => format!(
            "startup diagnostics unavailable: reader timed out after {}ms",
            timeout.as_millis()
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            "startup diagnostics unavailable: reader disconnected".to_owned()
        }
    }
}

fn read_startup_checkpoints(home: &Path) -> io::Result<String> {
    let path = home.join("daemon-recovery.log");
    if !std::fs::symlink_metadata(&path)?.file_type().is_file() {
        return Ok("startup diagnostics unavailable: log is not a regular file".to_owned());
    }
    let mut file = std::fs::File::open(path)?;
    let offset = file.metadata()?.len().saturating_sub(MAX_LOG_BYTES as u64);
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(MAX_LOG_BYTES as u64).read_to_end(&mut bytes)?;
    let mut captured = format!(
        "startup diagnostics: recent_bytes={} older_bytes_omitted={offset}; only fixed startup fields retained\n",
        bytes.len()
    );
    let mut observations = 0;
    for line in String::from_utf8_lossy(&bytes).lines() {
        if let Some(observation) = startup_observation(line) {
            captured.push_str(&observation);
            captured.push('\n');
            observations += 1;
        }
    }
    if observations == 0 {
        captured.push_str("no recognized startup observations\n");
    }
    Ok(captured)
}

fn startup_observation(line: &str) -> Option<String> {
    let (_, message) = line.split_once("] ")?;
    let mut fields = message.split_whitespace();
    let kind = fields.next()?;
    if kind == "startup_failure" {
        // Only the fixed classification is useful here. Never echo process
        // identity, attempt digests or arbitrary error text from the log.
        fields.next()?.strip_prefix("pid=")?.parse::<u32>().ok()?;
        let attempt = fields.next()?.strip_prefix("attempt=")?;
        if attempt.len() != 64 || !attempt.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        return match (fields.next()?, fields.next()) {
            ("code=psyche-schema-unsupported", None) => {
                Some("startup_failure code=psyche-schema-unsupported".to_owned())
            }
            ("code=mobile-configuration", None) => {
                Some("startup_failure code=mobile-configuration".to_owned())
            }
            ("code=mobile-initialization", None) => {
                Some("startup_failure code=mobile-initialization".to_owned())
            }
            ("code=store-not-a-database", None) => {
                Some("startup_failure code=store-not-a-database".to_owned())
            }
            ("code=store-corrupt", None) => Some("startup_failure code=store-corrupt".to_owned()),
            ("code=store-permission-denied", None) => {
                Some("startup_failure code=store-permission-denied".to_owned())
            }
            ("code=store-busy", None) => Some("startup_failure code=store-busy".to_owned()),
            ("code=store-unreadable", None) => {
                Some("startup_failure code=store-unreadable".to_owned())
            }
            _ => None,
        };
    }
    let phase = fields.next()?.strip_prefix("phase=")?;
    let (measurement, value) = fields.next()?.split_once('=')?;
    let observer = fields.next();
    let interval = fields.next();
    if fields.next().is_some() {
        return None;
    }
    // Allowlist producer fields rather than copying paths or arbitrary log text.
    let recognized = match (kind, measurement) {
        ("startup_budget", "remaining_ms") => matches!(phase, "before-spawn" | "after-spawn"),
        ("startup_checkpoint", "elapsed_ms") => matches!(
            phase,
            "daemon-store-begin"
                | "store-initialize-begin"
                | "store-connection-opened"
                | "store-connection-configured"
                | "store-ward-classified"
                | "store-ward-complete"
                | "store-runtime-failure-class-complete"
                | "store-runtime-complete"
                | "store-main-lock-acquired"
                | "store-main-schema-complete"
                | "store-commit-complete"
                | "store-initialize-end"
                | "hub-identity-ready"
                | "hub-status-returned"
                | "storage-health-returned"
                | "store-close-begin"
                | "daemon-store-end"
                | "status-publication-begin"
                | "status-publication-end"
                | "runtime-initialize-begin"
                | "orphaned-sessions-end"
                | "stale-created-sessions-end"
                | "afs-recovery-end"
                | "session-runtime-end"
                | "threads-scheduler-end"
                | "maintenance-scheduler-end"
                | "liveness-sweeper-end"
                | "automations-scheduler-end"
                | "mobile-gateway-end"
                | "api-accept-loop-enter"
        ),
        _ => false,
    };
    let value = value.parse::<u128>().ok()?;
    let mut record = recognized.then(|| format!("{kind} phase={phase} {measurement}={value}"))?;
    if let Some(observer) = observer {
        let observer = observer
            .strip_prefix("prior_observer_ms=")?
            .parse::<u128>()
            .ok()?;
        if kind != "startup_checkpoint" || observer > value {
            return None;
        }
        record.push_str(&format!(" prior_observer_ms={observer}"));
    }
    if let Some(interval) = interval {
        let interval = interval
            .strip_prefix("interval_us=")?
            .parse::<u128>()
            .ok()?;
        let max_interval = value.checked_mul(1000)?.checked_add(999)?;
        if kind != "startup_checkpoint" || observer.is_none() || interval > max_interval {
            return None;
        }
        record.push_str(&format!(" interval_us={interval}"));
    }
    Some(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn startup_failure_checkpoints_accept_split_phases_and_bounded_intervals() {
        for phase in [
            "store-connection-opened",
            "store-ward-classified",
            "store-runtime-failure-class-complete",
            "hub-identity-ready",
            "hub-status-returned",
            "storage-health-returned",
            "runtime-initialize-begin",
            "orphaned-sessions-end",
            "stale-created-sessions-end",
            "afs-recovery-end",
            "session-runtime-end",
            "threads-scheduler-end",
            "maintenance-scheduler-end",
            "liveness-sweeper-end",
            "automations-scheduler-end",
            "mobile-gateway-end",
            "api-accept-loop-enter",
        ] {
            let record = format!(
                "startup_checkpoint phase={phase} elapsed_ms=100 prior_observer_ms=50 interval_us=12345"
            );
            assert_eq!(
                startup_observation(&format!("[synthetic] {record}")),
                Some(record)
            );
        }
        let submillisecond = "startup_checkpoint phase=daemon-store-end elapsed_ms=0 prior_observer_ms=0 interval_us=999";
        assert_eq!(
            startup_observation(&format!("[synthetic] {submillisecond}")),
            Some(submillisecond.to_owned())
        );
        for invalid in [
            "startup_checkpoint phase=synthetic-private-value elapsed_ms=100 prior_observer_ms=0 interval_us=0",
            "startup_checkpoint phase=daemon-store-end elapsed_ms=100 interval_us=0",
            "startup_checkpoint phase=daemon-store-end elapsed_ms=100 prior_observer_ms=0 interval_us=101000",
            "startup_checkpoint phase=daemon-store-end elapsed_ms=100 prior_observer_ms=0 interval_us=synthetic-private-value",
            "startup_checkpoint phase=daemon-store-end elapsed_ms=100 prior_observer_ms=0 interval_us=1 extra=synthetic-private-value",
            "startup_checkpoint phase=daemon-store-end elapsed_ms=340282366920938463463374607431768211455 prior_observer_ms=0 interval_us=0",
            "startup_budget phase=before-spawn remaining_ms=100 prior_observer_ms=0 interval_us=0",
        ] {
            assert_eq!(startup_observation(&format!("[synthetic] {invalid}")), None);
        }
    }

    #[test]
    fn startup_failure_classification_rejects_unrecognized_or_extra_fields() {
        let prefix = format!(
            "[fixture] startup_failure pid=42 attempt={}",
            "b".repeat(64)
        );
        assert_eq!(
            startup_observation(&format!("{prefix} code=mobile-initialization")).as_deref(),
            Some("startup_failure code=mobile-initialization")
        );
        for invalid in [
            format!("{prefix} code=private"),
            format!("{prefix} code=mobile-configuration private"),
            "[fixture] startup_failure pid=42 attempt=private code=mobile-configuration".to_owned(),
        ] {
            assert_eq!(startup_observation(&invalid), None);
        }
    }

    #[test]
    fn startup_failure_checkpoints_preserve_timings_without_private_log_text() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        fs::write(
            home.path().join("daemon-recovery.log"),
            format!(
                "[synthetic] startup_budget phase=before-spawn remaining_ms=4900\n\
                 [synthetic] startup_budget phase=after-spawn remaining_ms=4800\n\
                 [synthetic] startup_checkpoint phase=store-runtime-complete elapsed_ms=3011\n\
                 [synthetic] startup_checkpoint phase=store-close-begin elapsed_ms=3012\n\
                 [synthetic] startup_checkpoint phase=store-initialize-end elapsed_ms=5300 prior_observer_ms=5100\n\
                 [synthetic] startup_checkpoint phase=store-close-begin elapsed_ms=500 prior_observer_ms=999999\n\
                 [synthetic] startup_checkpoint phase=store-close-begin elapsed_ms=500 prior_observer_ms=synthetic-private-value\n\
                 [synthetic] startup_checkpoint phase=store-close-begin elapsed_ms=500 prior_observer_ms=100 extra=synthetic-private-value\n\
                 [synthetic] private fixture path={} synthetic-private-value\n\
                 [synthetic] startup_checkpoint phase=synthetic-private-value elapsed_ms=1\n\
                 [synthetic] startup_budget phase=before-spawn remaining_ms=synthetic-private-value\n\
                 [synthetic] startup_budget phase=after-spawn remaining_ms=1 extra=synthetic-private-value\n",
                home.path().display()
            ),
        )?;
        let captured = capture_startup_checkpoints(home.path());
        assert!(captured.contains("startup_budget phase=before-spawn remaining_ms=4900"));
        assert!(captured.contains("startup_budget phase=after-spawn remaining_ms=4800"));
        assert!(
            captured.contains("startup_checkpoint phase=store-runtime-complete elapsed_ms=3011")
        );
        assert!(captured.contains("startup_checkpoint phase=store-close-begin elapsed_ms=3012"));
        assert!(captured.contains(
            "startup_checkpoint phase=store-initialize-end elapsed_ms=5300 prior_observer_ms=5100"
        ));
        assert!(!captured.contains("prior_observer_ms=999999"), "{captured}");
        assert!(!captured.contains("synthetic-private-value"), "{captured}");
        assert!(
            !captured.contains(&home.path().display().to_string()),
            "{captured}"
        );
        Ok(())
    }

    #[test]
    fn startup_failure_checkpoints_read_only_the_bounded_recent_tail() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let log = format!(
            "[synthetic] startup_budget phase=before-spawn remaining_ms=9999\n{}\n\
             [synthetic] startup_checkpoint phase=daemon-store-end elapsed_ms=3012\n",
            "x".repeat(MAX_LOG_BYTES * 2)
        );
        fs::write(home.path().join("daemon-recovery.log"), log)?;
        let captured = capture_startup_checkpoints(home.path());
        assert!(captured.contains("older_bytes_omitted="), "{captured}");
        assert!(captured.contains("startup_checkpoint phase=daemon-store-end elapsed_ms=3012"));
        assert!(!captured.contains("remaining_ms=9999"));
        assert!(captured.len() < MAX_LOG_BYTES);
        Ok(())
    }

    #[test]
    fn startup_failure_checkpoints_report_missing_or_nonregular_logs() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        assert!(capture_startup_checkpoints(home.path()).contains("NotFound"));
        fs::create_dir(home.path().join("daemon-recovery.log"))?;
        assert!(capture_startup_checkpoints(home.path()).contains("not a regular file"));
        Ok(())
    }

    #[test]
    fn startup_failure_checkpoints_do_not_invent_unavailable_timings() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        fs::write(
            home.path().join("daemon-recovery.log"),
            "unrelated log entry\n",
        )?;
        let captured = capture_startup_checkpoints(home.path());
        assert!(
            captured.contains("no recognized startup observations"),
            "{captured}"
        );
        Ok(())
    }

    #[test]
    fn startup_failure_checkpoints_do_not_wait_for_a_stalled_reader() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let captured = capture_with_reader(
            move || {
                release_rx.recv().unwrap();
                finished_tx.send(()).unwrap();
                Ok("synthetic late diagnostics".to_owned())
            },
            Duration::ZERO,
        );
        assert!(captured.contains("timed out"), "{captured}");
        release_tx.send(()).unwrap();
        finished_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }
}
