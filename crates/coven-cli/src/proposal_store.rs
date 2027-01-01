use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock},
};

use anyhow::{Context, Result};
use fs2::FileExt;
use uuid::Uuid;

/// A daemon normally has only a handful of human decisions outstanding. This
/// allows a substantial review backlog while keeping every bounded list pass
/// small enough for interactive use.
pub(crate) const MAX_PENDING_PROPOSALS: usize = 64;
/// Local transports accept at most 4 MiB request bodies. Sixty-four MiB leaves
/// room for several maximum-size encoded proposals while placing a meaningful
/// ceiling on persistent disk use and aggregate parse work.
pub(crate) const MAX_PENDING_PROPOSAL_BYTES: u64 = 64 * 1024 * 1024;
#[cfg(test)]
const MAX_RECORDED_RESTORE_STAGES: usize = 64;
#[cfg(test)]
const MAX_RECORDED_RESTORE_STAGE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(crate) struct RecordedStageCapacity {
    count_limit: usize,
    bytes_limit: u64,
}

impl RecordedStageCapacity {
    #[cfg(test)]
    const DEFAULT: Self = Self {
        count_limit: MAX_RECORDED_RESTORE_STAGES,
        bytes_limit: MAX_RECORDED_RESTORE_STAGE_BYTES,
    };
}

pub(crate) fn recorded_stage_capacity(
    conn: &rusqlite::Connection,
) -> Result<RecordedStageCapacity> {
    let (count, bytes): (i64, i64) = conn.query_row(
        "SELECT count_limit,bytes_limit FROM coven_restore_stage_capacity WHERE singleton=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    anyhow::ensure!(count > 0 && bytes > 0, "invalid restoration stage capacity");
    Ok(RecordedStageCapacity {
        count_limit: usize::try_from(count)?,
        bytes_limit: u64::try_from(bytes)?,
    })
}
pub(crate) const PROPOSAL_SCHEDULER_BATCH_LIMIT: usize = 16;
/// Human review should complete well inside a month; terminally rejecting
/// older proposals prevents abandoned decisions from reserving quota forever.
pub(crate) const PENDING_PROPOSAL_RETENTION_DAYS: i64 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProposalQuotaExceeded {
    Count {
        current_count: usize,
        attempted_count: usize,
        max_count: usize,
    },
    Bytes {
        current_bytes: u64,
        incoming_bytes: u64,
        attempted_bytes: u64,
        max_bytes: u64,
    },
}

impl std::fmt::Display for ProposalQuotaExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Count {
                current_count,
                attempted_count,
                max_count,
            } => write!(
                formatter,
                "pending proposal count quota exceeded: {current_count} existing, \
                 {attempted_count} attempted, {max_count} maximum"
            ),
            Self::Bytes {
                current_bytes,
                incoming_bytes,
                attempted_bytes,
                max_bytes,
            } => write!(
                formatter,
                "pending proposal byte quota exceeded: {current_bytes} existing bytes plus \
                 {incoming_bytes} incoming bytes is {attempted_bytes}, {max_bytes} maximum"
            ),
        }
    }
}

impl std::error::Error for ProposalQuotaExceeded {}

#[derive(Debug)]
pub(crate) enum RecordedStageQuotaExceeded {
    Count,
    Bytes,
    Inventory,
}

impl std::fmt::Display for RecordedStageQuotaExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let resource = match self {
            Self::Count => "count",
            Self::Bytes => "byte",
            Self::Inventory => "artifact inventory",
        };
        write!(
            formatter,
            "recorded restoration stage {resource} quota exceeded"
        )
    }
}

impl std::error::Error for RecordedStageQuotaExceeded {}

#[derive(Debug)]
pub(crate) struct RecordedStageProofFailure;

impl std::fmt::Display for RecordedStageProofFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("recorded restoration stage proof unavailable")
    }
}

impl std::error::Error for RecordedStageProofFailure {}

pub(crate) fn recorded_stage_proof_failure(error: &anyhow::Error) -> bool {
    error.is::<RecordedStageProofFailure>()
        || error
            .chain()
            .any(|cause| cause.is::<RecordedStageProofFailure>())
}

pub(crate) fn recorded_stage_quota_failure(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.is::<RecordedStageQuotaExceeded>())
}

pub(crate) fn quota_failure(error: &anyhow::Error) -> Option<&ProposalQuotaExceeded> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ProposalQuotaExceeded>())
}

fn process_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub(crate) struct ProposalStoreLock {
    _process: MutexGuard<'static, ()>,
    file: fs::File,
}

struct VerifiedRecordedStage {
    path: PathBuf,
    name: String,
    identity: (u64, u128),
}

impl ProposalStoreLock {
    pub(crate) fn check_recorded_stage_capacity(
        &self,
        home: &Path,
        path: &Path,
        incoming_bytes: u64,
        capacity: RecordedStageCapacity,
    ) -> Result<()> {
        self.check_recorded_stage_capacity_excluding(home, path, incoming_bytes, &[], capacity)
    }

    pub(crate) fn check_recorded_stage_capacity_after_retirement(
        &self,
        home: &Path,
        path: &Path,
        incoming_bytes: u64,
        stages: &[String],
        replay: &[u8],
        capacity: RecordedStageCapacity,
    ) -> Result<()> {
        self.verify_recorded_stages(home, stages, replay)
            .context(RecordedStageProofFailure)?;
        self.check_recorded_stage_capacity_excluding(home, path, incoming_bytes, stages, capacity)
    }

    fn check_recorded_stage_capacity_excluding(
        &self,
        home: &Path,
        path: &Path,
        incoming_bytes: u64,
        proven_retiring_stages: &[String],
        capacity: RecordedStageCapacity,
    ) -> Result<()> {
        let dir = home.join("pending");
        anyhow::ensure!(path.parent() == Some(dir.as_path()));
        let usage = pending_proposal_usage(&dir, Some(path))?;
        validate_quota(usage, incoming_bytes)?;
        validate_recorded_stage_quota(&dir, incoming_bytes, proven_retiring_stages, capacity)
    }

    pub(crate) fn verify_and_sync_recorded_pending(
        &self,
        home: &Path,
        path: &Path,
        expected: &[u8],
    ) -> Result<bool> {
        anyhow::ensure!(path.parent() == Some(home.join("pending").as_path()));
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
            );
        }
        let file = options.open(path)?;
        let metadata = file.metadata()?;
        anyhow::ensure!(
            metadata.is_file() && metadata.len() <= MAX_PENDING_PROPOSAL_BYTES,
            "recorded pending publication is not a bounded regular file"
        );
        let mut bytes = Vec::new();
        (&file)
            .take(MAX_PENDING_PROPOSAL_BYTES + 1)
            .read_to_end(&mut bytes)?;
        anyhow::ensure!(
            bytes.len() as u64 <= MAX_PENDING_PROPOSAL_BYTES,
            "recorded pending publication exceeds the byte limit"
        );
        if bytes != expected {
            return Ok(false);
        }
        crate::durable_fs::sync_file(&file)?;
        crate::durable_fs::sync_parent(path)?;
        Ok(true)
    }

    pub(crate) fn retire_recorded_stages(
        &self,
        home: &Path,
        stages: &[String],
        replay: &[u8],
    ) -> Result<()> {
        for name in stages {
            if let Some(stage) = verified_recorded_stage(home, name, replay)? {
                retire_verified_recorded_stage(home, stage, replay)?;
            }
        }
        Ok(())
    }

    pub(crate) fn verify_recorded_stages(
        &self,
        home: &Path,
        stages: &[String],
        replay: &[u8],
    ) -> Result<()> {
        for name in stages {
            verified_recorded_stage(home, name, replay)?;
        }
        Ok(())
    }

    fn acquire(pending_dir: &Path) -> Result<Self> {
        crate::durable_fs::create_dir_all(pending_dir)
            .with_context(|| format!("creating {}", pending_dir.display()))?;
        let process = process_lock()
            .lock()
            .map_err(|_| anyhow::anyhow!("pending proposal store lock is poisoned"))?;
        let lock_path = pending_dir.join(".quota.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("opening pending proposal lock {}", lock_path.display()))?;
        file.lock_exclusive()
            .with_context(|| format!("locking pending proposal store {}", pending_dir.display()))?;
        Ok(Self {
            _process: process,
            file,
        })
    }
}

impl Drop for ProposalStoreLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

pub(crate) fn is_active_proposal_file(name: &str) -> bool {
    name.ends_with(".json")
        || name.ends_with(".json.approve.deciding")
        || name.ends_with(".json.reject.deciding")
}

pub(crate) fn is_pending_proposal_file(name: &str) -> bool {
    name.ends_with(".json")
}

fn is_non_utf8_active_proposal_name(name: &OsStr) -> bool {
    if name.to_str().is_some() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        let name = name.as_bytes();
        [
            b".json".as_slice(),
            b".json.approve.deciding".as_slice(),
            b".json.reject.deciding".as_slice(),
        ]
        .into_iter()
        .any(|suffix| name.ends_with(suffix))
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn quarantine_locked(pending_dir: &Path, path: &Path, reason: &str) -> Result<Option<PathBuf>> {
    anyhow::ensure!(
        path.parent() == Some(pending_dir),
        "pending proposal quarantine source is outside the proposal store"
    );
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading quarantine source {}", path.display()))
        }
    }
    let file_name = path
        .file_name()
        .context("pending proposal quarantine source has no filename")?;
    let quarantine_dir = pending_dir.join("quarantine");
    crate::durable_fs::create_dir_all(&quarantine_dir)
        .with_context(|| format!("creating {}", quarantine_dir.display()))?;
    let destination_name = file_name.to_str().map_or_else(
        || format!("non-utf8.{reason}.{}", Uuid::new_v4()),
        |file_name| format!("{file_name}.{reason}.{}", Uuid::new_v4()),
    );
    crate::durable_fs::sync_parent(&quarantine_dir)?;
    let destination = quarantine_dir.join(destination_name);
    fs::rename(path, &destination).with_context(|| {
        format!(
            "quarantining pending proposal {} at {}",
            path.display(),
            destination.display()
        )
    })?;
    crate::durable_fs::sync_parent(&destination)?;
    crate::durable_fs::sync_parent(path)?;
    Ok(Some(destination))
}

fn reconcile_non_utf8_active_names_locked(pending_dir: &Path) -> Result<()> {
    for entry in fs::read_dir(pending_dir)
        .with_context(|| format!("reading pending proposal store {}", pending_dir.display()))?
    {
        let entry = entry?;
        if !is_non_utf8_active_proposal_name(&entry.file_name()) {
            continue;
        }
        quarantine_locked(pending_dir, &entry.path(), "invalid-name")?;
    }
    Ok(())
}

pub(crate) fn reconcile_invalid_active_names(coven_home: &Path) -> Result<()> {
    let pending_dir = coven_home.join("pending");
    match fs::symlink_metadata(&pending_dir) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => anyhow::bail!("pending proposal store is not a directory"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("reading pending proposal store {}", pending_dir.display())
            })
        }
    }
    let _guard = ProposalStoreLock::acquire(&pending_dir)?;
    reconcile_non_utf8_active_names_locked(&pending_dir)
}

/// Run `observe` under the pending proposal store lock, so that what it sees
/// of pending, claim and quarantine names is consistent with every rename in
/// the store (each of which takes this lock). Without a pending directory
/// there is no entry to observe and nothing to lock.
pub(crate) fn with_store_lock<T>(
    coven_home: &Path,
    observe: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let pending_dir = coven_home.join("pending");
    match fs::symlink_metadata(&pending_dir) {
        Ok(metadata) if metadata.file_type().is_dir() => {
            let _guard = ProposalStoreLock::acquire(&pending_dir)?;
            observe()
        }
        Ok(_) => anyhow::bail!("pending proposal store is not a directory"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => observe(),
        Err(error) => Err(error)
            .with_context(|| format!("reading pending proposal store {}", pending_dir.display())),
    }
}

pub(crate) fn quarantine(coven_home: &Path, path: &Path, reason: &str) -> Result<Option<PathBuf>> {
    let pending_dir = coven_home.join("pending");
    anyhow::ensure!(
        path.parent() == Some(pending_dir.as_path()),
        "pending proposal quarantine source is outside the proposal store"
    );
    let _guard = ProposalStoreLock::acquire(&pending_dir)?;
    quarantine_locked(&pending_dir, path, reason)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PendingProposalUsage {
    count: usize,
    bytes: u64,
}

// Count a missing replayable envelope against intake even while its file
// is absent. A later submission must not take the owner's recovery slot.
fn reserved_window_bytes(pending_dir: &Path) -> Result<BTreeMap<String, u64>> {
    let home = pending_dir
        .parent()
        .context("pending directory has no parent")?;
    let Some(conn) =
        crate::store::open_existing_store_read_only(&home.join(crate::STORE_FILE_NAME))?
    else {
        return Ok(BTreeMap::new());
    };
    // A store from an older daemon can be opened read-only before migration.
    let present: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='coven_window_replay')",
        [], |row| row.get(0),
    )?;
    if !present {
        return Ok(BTreeMap::new());
    }
    let mut stmt = conn.prepare("SELECT proposal_id, length(envelope) FROM coven_window_replay")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut reserved = BTreeMap::new();
    for row in rows {
        let (id, bytes) = row?;
        reserved.insert(id, u64::try_from(bytes)?);
    }
    Ok(reserved)
}

fn window_file_id(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let name = name
        .strip_suffix(".approve.deciding")
        .or_else(|| name.strip_suffix(".reject.deciding"))
        .unwrap_or(name);
    let stem = name.strip_suffix(".json")?;
    let (familiar, id) = stem.split_at_checked(36)?;
    Uuid::parse_str(familiar).ok()?;
    let id = id.strip_prefix('-')?;
    Uuid::parse_str(id).ok()?;
    Some(id)
}

fn pending_proposal_usage(
    pending_dir: &Path,
    excluded_path: Option<&Path>,
) -> Result<PendingProposalUsage> {
    reconcile_non_utf8_active_names_locked(pending_dir)?;
    let mut reserved = reserved_window_bytes(pending_dir)?;
    if let Some(id) = excluded_path.and_then(window_file_id) {
        reserved.remove(id);
    }
    let mut usage = PendingProposalUsage::default();
    for entry in fs::read_dir(pending_dir)
        .with_context(|| format!("reading pending proposal store {}", pending_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if excluded_path.is_some_and(|excluded| path == excluded) {
            continue;
        }
        let name = entry.file_name();
        if !name.to_str().is_some_and(is_active_proposal_file) {
            continue;
        }
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("reading pending proposal metadata {}", path.display()))?;
        if !metadata.file_type().is_file() {
            continue;
        }
        usage.count = usage.count.saturating_add(1);
        let bound_bytes = window_file_id(&path)
            .and_then(|id| reserved.remove(id))
            .unwrap_or_default();
        usage.bytes = usage.bytes.saturating_add(metadata.len().max(bound_bytes));
        if excluded_path.is_none()
            && (usage.count >= MAX_PENDING_PROPOSALS || usage.bytes >= MAX_PENDING_PROPOSAL_BYTES)
        {
            break;
        }
    }
    for bytes in reserved.into_values() {
        usage.count = usage.count.saturating_add(1);
        usage.bytes = usage.bytes.saturating_add(bytes);
    }
    Ok(usage)
}

pub(crate) fn validate_replay_capacity(conn: &rusqlite::Connection, incoming: usize) -> Result<()> {
    let (count, bytes): (i64, i64) = conn.query_row(
        "SELECT count(*), coalesce(sum(length(envelope)),0) FROM coven_window_replay",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    validate_quota(
        PendingProposalUsage {
            count: count.try_into()?,
            bytes: bytes.try_into()?,
        },
        incoming.try_into()?,
    )
}

fn validate_quota(usage: PendingProposalUsage, incoming_bytes: u64) -> Result<()> {
    let attempted_count = usage.count.saturating_add(1);
    if attempted_count > MAX_PENDING_PROPOSALS {
        return Err(ProposalQuotaExceeded::Count {
            current_count: usage.count,
            attempted_count,
            max_count: MAX_PENDING_PROPOSALS,
        }
        .into());
    }
    let attempted_bytes = usage.bytes.saturating_add(incoming_bytes);
    if attempted_bytes > MAX_PENDING_PROPOSAL_BYTES {
        return Err(ProposalQuotaExceeded::Bytes {
            current_bytes: usage.bytes,
            incoming_bytes,
            attempted_bytes,
            max_bytes: MAX_PENDING_PROPOSAL_BYTES,
        }
        .into());
    }
    Ok(())
}

fn validate_recorded_stage_quota(
    directory: &Path,
    incoming_bytes: u64,
    proven_retiring_stages: &[String],
    capacity: RecordedStageCapacity,
) -> Result<()> {
    let mut count = 0_usize;
    let mut bytes = 0_u64;
    let mut entries = 0_usize;
    let mut retiring_present = 0_usize;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        entries = entries.saturating_add(1);
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(".restore-"))
        {
            continue;
        }
        if entry.file_name().to_str().is_some_and(|name| {
            proven_retiring_stages
                .iter()
                .any(|retiring| retiring == name)
        }) {
            retiring_present = retiring_present.saturating_add(1);
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())?;
        count = count.saturating_add(1);
        bytes = bytes.saturating_add(metadata.len());
    }
    let quarantine = directory.join("quarantine");
    match fs::symlink_metadata(&quarantine) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "restoration quarantine is not a real directory"
            );
            for entry in fs::read_dir(&quarantine)? {
                let _ = entry?;
                entries = entries.saturating_add(1);
            }
        }
    }
    // A no-clobber publish can briefly hold both the stage and destination
    // names. A process exit in that interval must leave a complete census.
    if entries.saturating_sub(retiring_present).saturating_add(2)
        > crate::ward_audit_census::MAX_ARTIFACT_ENTRIES
    {
        return Err(RecordedStageQuotaExceeded::Inventory.into());
    }
    if count.saturating_add(1) > capacity.count_limit {
        return Err(RecordedStageQuotaExceeded::Count.into());
    }
    if bytes.saturating_add(incoming_bytes) > capacity.bytes_limit {
        return Err(RecordedStageQuotaExceeded::Bytes.into());
    }
    Ok(())
}

fn validate_replacement_quota(usage: PendingProposalUsage, incoming_bytes: u64) -> Result<()> {
    let attempted_bytes = usage.bytes.saturating_add(incoming_bytes);
    if attempted_bytes > MAX_PENDING_PROPOSAL_BYTES {
        return Err(ProposalQuotaExceeded::Bytes {
            current_bytes: usage.bytes,
            incoming_bytes,
            attempted_bytes,
            max_bytes: MAX_PENDING_PROPOSAL_BYTES,
        }
        .into());
    }
    Ok(())
}

fn write_atomic(path: &Path, body: &[u8]) -> Result<()> {
    let pending_dir = path
        .parent()
        .context("pending proposal path has no parent")?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("pending proposal has a non-UTF-8 filename")?;
    let staged = pending_dir.join(format!(".{file_name}.{}.staged", Uuid::new_v4()));
    let write_result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&staged)
            .with_context(|| format!("creating pending proposal stage {}", staged.display()))?;
        file.write_all(body)
            .with_context(|| format!("writing pending proposal stage {}", staged.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing pending proposal stage {}", staged.display()))?;
        fs::rename(&staged, path)
            .with_context(|| format!("committing pending proposal {}", path.display()))?;
        crate::durable_fs::sync_parent(path)
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    write_result
}

pub(crate) fn publish_new(coven_home: &Path, path: &Path, body: &[u8]) -> Result<()> {
    let pending_dir = coven_home.join("pending");
    anyhow::ensure!(
        path.parent() == Some(pending_dir.as_path()),
        "pending proposal path is outside the proposal store"
    );
    let _guard = ProposalStoreLock::acquire(&pending_dir)?;
    let usage = pending_proposal_usage(&pending_dir, None)?;
    validate_quota(usage, u64::try_from(body.len()).unwrap_or(u64::MAX))?;
    write_atomic(path, body)
}

/// Publish a recovery copy without replacing an entry which appeared while
/// the snapshot was being checked. A partial write never becomes pending.
#[cfg(test)]
pub(crate) fn restore_missing(coven_home: &Path, path: &Path, body: &[u8]) -> Result<()> {
    let dir = coven_home.join("pending");
    anyhow::ensure!(path.parent() == Some(dir.as_path()));
    lock_for_restore(coven_home)?.publish(coven_home, path, body)
}

pub(crate) fn lock_for_restore(home: &Path) -> Result<ProposalStoreLock> {
    ProposalStoreLock::acquire(&home.join("pending"))
}

impl ProposalStoreLock {
    /// The exact stage basename is committed before this method creates any
    /// file, so a crashed write can be attributed by its durable row.
    pub(crate) fn publish_recorded(
        &self,
        home: &Path,
        path: &Path,
        stage_name: &str,
        body: &[u8],
        capacity: RecordedStageCapacity,
    ) -> Result<()> {
        let dir = home.join("pending");
        anyhow::ensure!(path.parent() == Some(dir.as_path()));
        anyhow::ensure!(
            valid_recorded_stage_name(stage_name),
            "invalid recorded restoration stage name"
        );
        self.check_recorded_stage_capacity(home, path, body.len() as u64, capacity)?;
        let stage_path = dir.join(stage_name);
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&stage_path).with_context(|| {
            format!(
                "creating recorded restoration stage {}",
                stage_path.display()
            )
        })?;
        // The TempPath owns deletion on drop. Only give it ownership after
        // exclusive creation; a failed collision must preserve the old stage.
        let temporary_path = tempfile::TempPath::try_from_path(stage_path.clone())?;
        let mut stage = tempfile::NamedTempFile::from_parts(file, temporary_path);
        let stage_result = (|| -> Result<()> {
            stage.write_all(body)?;
            stage.as_file().sync_all()?;
            crate::durable_fs::sync_parent(&stage_path)?;
            #[cfg(feature = "threads-test-clock")]
            if home
                .join("test-fixtures/threads-deterministic-clock/restore-after-stage-sync")
                .exists()
            {
                crate::threads_clock::pause_final_commit_if_requested(home)?;
            }
            Ok(())
        })();
        if let Err(error) = stage_result {
            stage
                .keep()
                .context("retaining uncertain restoration stage")?;
            return Err(error);
        }
        if let Err(error) = stage.persist_noclobber(path) {
            let source = error.error;
            error
                .file
                .keep()
                .context("retaining unpublished restoration stage")?;
            return Err(source.into());
        }
        // A no-clobber implementation can leave its original hard link after
        // publishing. Retire only this verified, recorded derivative.
        self.retire_recorded_stages(home, &[stage_name.to_owned()], body)?;
        crate::durable_fs::sync_parent(path)
    }

    #[cfg(test)]
    pub(crate) fn publish(&self, home: &Path, path: &Path, body: &[u8]) -> Result<()> {
        let dir = home.join("pending");
        anyhow::ensure!(path.parent() == Some(dir.as_path()));
        let usage = pending_proposal_usage(&dir, Some(path))?;
        validate_quota(usage, body.len() as u64)?;
        let mut stage = tempfile::NamedTempFile::new_in(&dir)?;
        stage.write_all(body)?;
        stage.as_file().sync_all()?;
        #[cfg(feature = "threads-test-clock")]
        if home
            .join("test-fixtures/threads-deterministic-clock/restore-after-stage-sync")
            .exists()
        {
            crate::threads_clock::pause_final_commit_if_requested(home)?;
        }
        stage.persist_noclobber(path)?;
        crate::durable_fs::sync_parent(path)
    }
}

fn valid_recorded_stage_name(name: &str) -> bool {
    name.strip_prefix(".restore-")
        .and_then(|name| name.strip_suffix(".staged"))
        .and_then(|name| Uuid::parse_str(name).ok())
        .is_some_and(|id| format!(".restore-{id}.staged") == name)
}

fn verified_recorded_stage(
    home: &Path,
    name: &str,
    replay: &[u8],
) -> Result<Option<VerifiedRecordedStage>> {
    anyhow::ensure!(
        valid_recorded_stage_name(name),
        "invalid recorded stage name"
    );
    let path = home.join("pending").join(name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        metadata.file_type().is_file() && metadata.len() <= replay.len() as u64,
        "recorded restoration stage is not a bounded regular file"
    );
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(&path)?;
    anyhow::ensure!(file.metadata()?.is_file(), "recorded stage changed type");
    let identity = recorded_stage_file_identity(&file)?;
    let mut observed = Vec::new();
    (&file)
        .take(replay.len() as u64 + 1)
        .read_to_end(&mut observed)?;
    anyhow::ensure!(
        replay.starts_with(&observed),
        "recorded stage is not a prefix of its bound replay"
    );
    Ok(Some(VerifiedRecordedStage {
        path,
        name: name.to_owned(),
        identity,
    }))
}

#[cfg(unix)]
fn recorded_stage_file_identity(file: &fs::File) -> Result<(u64, u128)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok((metadata.dev(), u128::from(metadata.ino())))
}

#[cfg(windows)]
fn recorded_stage_file_identity(file: &fs::File) -> Result<(u64, u128)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ID_INFO,
    };
    let mut attributes = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` holds a live handle and `attributes` is writable for this call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut attributes) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    anyhow::ensure!(
        attributes.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "recorded stage is a Windows reparse point"
    );
    let mut info = FILE_ID_INFO::default();
    // SAFETY: `file` holds a live handle and `info` is a writable FILE_ID_INFO.
    let result = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as _,
            FileIdInfo,
            std::ptr::addr_of_mut!(info).cast(),
            u32::try_from(std::mem::size_of::<FILE_ID_INFO>())?,
        )
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let id = u128::from_le_bytes(info.FileId.Identifier);
    anyhow::ensure!(
        id != 0 && id != u128::MAX,
        "unusable recorded stage file ID"
    );
    Ok((info.VolumeSerialNumber, id))
}

#[cfg(not(any(unix, windows)))]
fn recorded_stage_file_identity(_file: &fs::File) -> Result<(u64, u128)> {
    anyhow::bail!("recorded stage file identity unsupported on this platform")
}

fn retire_verified_recorded_stage(
    home: &Path,
    stage: VerifiedRecordedStage,
    replay: &[u8],
) -> Result<()> {
    // Reopen without following links immediately before unlink. Equal bytes
    // at the same pathname are insufficient if another file replaced the
    // one whose derivative authority was proven above.
    let current = verified_recorded_stage(home, &stage.name, replay)?
        .context("recorded stage disappeared before retirement")?;
    anyhow::ensure!(
        current.identity == stage.identity && current.path == stage.path,
        "recorded stage identity changed before retirement"
    );
    fs::remove_file(&stage.path)?;
    crate::durable_fs::sync_parent(&stage.path)
}

pub(crate) fn replace_existing(path: &Path, body: &[u8]) -> Result<()> {
    let pending_dir = path
        .parent()
        .context("pending proposal path has no parent")?;
    let _guard = ProposalStoreLock::acquire(pending_dir)?;
    anyhow::ensure!(
        path.exists(),
        "pending proposal disappeared before replacement"
    );
    let usage = pending_proposal_usage(pending_dir, Some(path))?;
    // Replacing a live proposal does not add an item. Ignoring the count cap
    // here lets rejection/expiry drain a pre-existing over-quota directory
    // after restart while the byte cap still prevents persistent growth.
    validate_replacement_quota(usage, u64::try_from(body.len()).unwrap_or(u64::MAX))?;
    write_atomic(path, body)
}

pub(crate) fn replace_existing_for_terminal_decision(path: &Path, body: &[u8]) -> Result<()> {
    let pending_dir = path
        .parent()
        .context("pending proposal path has no parent")?;
    let _guard = ProposalStoreLock::acquire(pending_dir)?;
    anyhow::ensure!(
        path.exists(),
        "pending proposal disappeared before replacement"
    );
    let incoming_bytes = u64::try_from(body.len()).unwrap_or(u64::MAX);
    if incoming_bytes > MAX_PENDING_PROPOSAL_BYTES {
        return Err(ProposalQuotaExceeded::Bytes {
            current_bytes: 0,
            incoming_bytes,
            attempted_bytes: incoming_bytes,
            max_bytes: MAX_PENDING_PROPOSAL_BYTES,
        }
        .into());
    }
    // Rejection and expiry never mutate a target and immediately consume the
    // claim after the terminal audit. Permit their small durable request
    // rewrite even when existing files already fill the aggregate quota so
    // operators and the scheduler can drain that backlog safely.
    write_atomic(path, body)
}

pub(crate) fn rename_existing(source: &Path, destination: &Path) -> Result<()> {
    let pending_dir = source
        .parent()
        .context("pending proposal source has no parent")?;
    anyhow::ensure!(
        destination.parent() == Some(pending_dir),
        "pending proposal rename leaves the proposal store"
    );
    let _guard = ProposalStoreLock::acquire(pending_dir)?;
    fs::rename(source, destination).with_context(|| {
        format!(
            "renaming pending proposal {} to {}",
            source.display(),
            destination.display()
        )
    })?;
    crate::durable_fs::sync_parent(destination)
}

pub(crate) fn remove_existing(path: &Path) -> Result<()> {
    let pending_dir = path
        .parent()
        .context("pending proposal path has no parent")?;
    let _guard = ProposalStoreLock::acquire(pending_dir)?;
    fs::remove_file(path)
        .with_context(|| format!("removing pending proposal {}", path.display()))?;
    crate::durable_fs::sync_parent(path)
}

/// Re-establish the claim barrier before recovering an older applying state.
pub(crate) fn sync_existing(path: &Path) -> Result<()> {
    let parent = path.parent().context("proposal claim has no parent")?;
    let _guard = ProposalStoreLock::acquire(parent)?;
    let directory = crate::durable_fs::open_directory(parent)?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "proposal claim is not a regular file"
    );
    crate::durable_fs::sync_file(&file)?;
    crate::durable_fs::sync_directory(&directory)
}

// Scheduler pass ordering: a durable cursor rotates bounded batches through a
// backlog so no proposal is starved. Decisions about each candidate stay with
// the API coordinator.

fn scheduler_cursor_path(coven_home: &Path) -> PathBuf {
    coven_home.join("pending").join(".scheduler-cursor")
}

pub(crate) fn read_scheduler_cursor(coven_home: &Path) -> Option<String> {
    let cursor = fs::read_to_string(scheduler_cursor_path(coven_home)).ok()?;
    let cursor = cursor.trim();
    (!cursor.is_empty()
        && !cursor.contains(['/', '\\'])
        && crate::proposal_store::is_active_proposal_file(cursor))
    .then(|| cursor.to_string())
}

pub(crate) fn write_scheduler_cursor(coven_home: &Path, cursor: &str) -> Result<()> {
    let path = scheduler_cursor_path(coven_home);
    let pending_dir = path
        .parent()
        .context("proposal scheduler cursor has no parent")?;
    fs::create_dir_all(pending_dir)
        .with_context(|| format!("creating {}", pending_dir.display()))?;
    let staged = pending_dir.join(format!(".scheduler-cursor.{}.staged", Uuid::new_v4()));
    let write_result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&staged)
            .with_context(|| format!("creating proposal scheduler cursor {}", staged.display()))?;
        file.write_all(cursor.as_bytes())
            .with_context(|| format!("writing proposal scheduler cursor {}", staged.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing proposal scheduler cursor {}", staged.display()))?;
        fs::rename(&staged, &path)
            .with_context(|| format!("committing proposal scheduler cursor {}", path.display()))
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    write_result
}

fn retain_smallest_scheduler_candidate(
    candidates: &mut BTreeMap<String, PathBuf>,
    name: String,
    path: PathBuf,
) {
    candidates.insert(name, path);
    if candidates.len() > crate::proposal_store::PROPOSAL_SCHEDULER_BATCH_LIMIT {
        candidates.pop_last();
    }
}

pub(crate) fn scheduler_candidate_batch(coven_home: &Path) -> Result<Vec<(String, PathBuf)>> {
    let pending_dir = coven_home.join("pending");
    crate::proposal_store::reconcile_invalid_active_names(coven_home)?;
    let entries = match fs::read_dir(&pending_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading proposal scheduler {}", pending_dir.display()))
        }
    };
    let cursor = read_scheduler_cursor(coven_home);
    let mut after = BTreeMap::new();
    let mut wrapped = BTreeMap::new();
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !crate::proposal_store::is_active_proposal_file(&name) {
            continue;
        }
        let path = entry.path();
        if cursor
            .as_ref()
            .is_none_or(|cursor| name.as_str() > cursor.as_str())
        {
            retain_smallest_scheduler_candidate(&mut after, name, path);
        } else {
            retain_smallest_scheduler_candidate(&mut wrapped, name, path);
        }
    }
    let mut candidates: Vec<_> = after.into_iter().collect();
    let remaining =
        crate::proposal_store::PROPOSAL_SCHEDULER_BATCH_LIMIT.saturating_sub(candidates.len());
    candidates.extend(wrapped.into_iter().take(remaining));
    Ok(candidates)
}

#[cfg(test)]
#[path = "proposal_store/scheduler_tests.rs"]
mod scheduler_tests;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use super::*;

    const EXPECTED_MAX_PENDING_PROPOSAL_BYTES: u64 = 64 * 1024 * 1024;

    fn pending_path(home: &Path) -> PathBuf {
        home.join("pending")
            .join(format!("{}-{}.json", Uuid::new_v4(), Uuid::new_v4()))
    }

    #[test]
    fn failed_publication_barrier_leaves_recoverable_file_and_returns_error() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("proposal.json");
        crate::durable_fs::fail_next_directory_sync();
        assert!(write_atomic(&path, b"durable contents").is_err());
        assert_eq!(fs::read(&path)?, b"durable contents");
        sync_existing(&path)?;
        Ok(())
    }

    #[test]
    fn concurrent_creators_do_not_over_admit_the_count_boundary() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pending_dir = temp.path().join("pending");
        fs::create_dir_all(&pending_dir)?;
        for _ in 0..(MAX_PENDING_PROPOSALS - 1) {
            fs::write(pending_path(temp.path()), b"existing")?;
        }
        let barrier = Arc::new(Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let home = temp.path().to_path_buf();
                let path = pending_path(&home);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    publish_new(&home, &path, b"incoming")
                })
            })
            .collect();

        let results: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().expect("quota worker did not panic"))
            .collect();

        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| result.as_ref().err().and_then(quota_failure).is_some())
                .count(),
            7
        );
        let _guard = ProposalStoreLock::acquire(&pending_dir)?;
        assert_eq!(
            pending_proposal_usage(&pending_dir, None)?.count,
            MAX_PENDING_PROPOSALS
        );
        Ok(())
    }

    #[test]
    fn concurrent_creators_do_not_over_admit_the_byte_boundary() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pending_dir = temp.path().join("pending");
        fs::create_dir_all(&pending_dir)?;
        let existing = pending_path(temp.path());
        let file = fs::File::create(existing)?;
        file.set_len(EXPECTED_MAX_PENDING_PROPOSAL_BYTES - 32)?;
        let barrier = Arc::new(Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let home = temp.path().to_path_buf();
                let path = pending_path(&home);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    publish_new(&home, &path, &[b'x'; 32])
                })
            })
            .collect();

        let results: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().expect("quota worker did not panic"))
            .collect();

        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| result.as_ref().err().and_then(quota_failure).is_some())
                .count(),
            1
        );
        let total_bytes = fs::read_dir(&pending_dir)?.try_fold(0_u64, |total, entry| {
            let entry = entry?;
            if is_active_proposal_file(&entry.file_name().to_string_lossy()) {
                total
                    .checked_add(entry.metadata()?.len())
                    .ok_or_else(|| std::io::Error::other("test byte total overflowed"))
            } else {
                Ok(total)
            }
        })?;
        assert_eq!(total_bytes, EXPECTED_MAX_PENDING_PROPOSAL_BYTES);
        Ok(())
    }

    #[test]
    fn recorded_stage_collision_preserves_existing_bytes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pending = temp.path().join("pending");
        fs::create_dir_all(&pending)?;
        let path = pending_path(temp.path());
        let name = format!(".restore-{}.staged", Uuid::new_v4());
        let stage = pending.join(&name);
        fs::write(&stage, b"surviving interrupted stage")?;
        let lock = lock_for_restore(temp.path())?;
        assert!(lock
            .publish_recorded(
                temp.path(),
                &path,
                &name,
                b"new replay",
                RecordedStageCapacity::DEFAULT
            )
            .is_err());
        assert_eq!(fs::read(&stage)?, b"surviving interrupted stage");
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn recorded_stage_replacement_after_proof_is_not_unlinked() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pending = temp.path().join("pending");
        fs::create_dir_all(&pending)?;
        let name = format!(".restore-{}.staged", Uuid::new_v4());
        let stage = pending.join(&name);
        let moved = pending.join("original-stage-retained");
        let replay = b"bound replay";
        fs::write(&stage, replay)?;
        let proven = verified_recorded_stage(temp.path(), &name, replay)?
            .context("the initial stage was not proven")?;
        fs::rename(&stage, &moved)?;
        fs::write(&stage, replay)?;
        assert!(retire_verified_recorded_stage(temp.path(), proven, replay).is_err());
        assert_eq!(fs::read(&stage)?, replay);
        assert_eq!(fs::read(&moved)?, replay);
        Ok(())
    }

    #[test]
    fn recorded_stage_count_is_bounded_before_another_file_is_created() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pending = temp.path().join("pending");
        fs::create_dir_all(&pending)?;
        for _ in 0..MAX_RECORDED_RESTORE_STAGES {
            fs::write(
                pending.join(format!(".restore-{}.staged", Uuid::new_v4())),
                b"",
            )?;
        }
        let path = pending_path(temp.path());
        let stage = format!(".restore-{}.staged", Uuid::new_v4());
        let lock = lock_for_restore(temp.path())?;
        let error = lock
            .publish_recorded(
                temp.path(),
                &path,
                &stage,
                b"replay",
                RecordedStageCapacity::DEFAULT,
            )
            .expect_err("the stage budget must hold the new publication");
        assert!(recorded_stage_quota_failure(&error));
        assert!(!pending.join(stage).exists() && !path.exists());
        Ok(())
    }

    #[test]
    fn recorded_stage_bytes_are_bounded_before_another_file_is_created() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pending = temp.path().join("pending");
        fs::create_dir_all(&pending)?;
        fs::File::create(pending.join(format!(".restore-{}.staged", Uuid::new_v4())))?
            .set_len(MAX_RECORDED_RESTORE_STAGE_BYTES)?;
        let path = pending_path(temp.path());
        let stage = format!(".restore-{}.staged", Uuid::new_v4());
        let lock = lock_for_restore(temp.path())?;
        let error = lock
            .publish_recorded(
                temp.path(),
                &path,
                &stage,
                b"x",
                RecordedStageCapacity::DEFAULT,
            )
            .expect_err("the stage byte budget must hold the new publication");
        assert!(recorded_stage_quota_failure(&error));
        assert!(!pending.join(stage).exists() && !path.exists());
        Ok(())
    }

    #[test]
    fn expanded_stage_limit_cannot_exceed_complete_inventory_headroom() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pending = temp.path().join("pending");
        let quarantine = pending.join("quarantine");
        fs::create_dir_all(&quarantine)?;
        let path = pending_path(temp.path());
        let lock = lock_for_restore(temp.path())?;
        for index in 0..4094 {
            fs::File::create(quarantine.join(format!("entry-{index}")))?;
        }
        let expanded = RecordedStageCapacity {
            count_limit: 5000,
            bytes_limit: MAX_RECORDED_RESTORE_STAGE_BYTES,
        };
        let full = lock
            .check_recorded_stage_capacity(temp.path(), &path, 1, expanded)
            .expect_err("one new stage would exceed the complete census bound");
        assert!(recorded_stage_quota_failure(&full), "{full:#}");
        fs::remove_file(quarantine.join("entry-4093"))?;
        let transiently_full = lock
            .check_recorded_stage_capacity(temp.path(), &path, 1, expanded)
            .expect_err("the stage and no-clobber destination need two entries");
        assert!(recorded_stage_quota_failure(&transiently_full));
        fs::remove_file(quarantine.join("entry-4092"))?;
        let stage_name = format!(".restore-{}.staged", Uuid::new_v4());
        let stage = pending.join(&stage_name);
        fs::write(&stage, b"x")?;
        lock.check_recorded_stage_capacity_after_retirement(
            temp.path(),
            &path,
            1,
            std::slice::from_ref(&stage_name),
            b"x",
            expanded,
        )?;
        let still_full = lock
            .check_recorded_stage_capacity(temp.path(), &path, 1, expanded)
            .expect_err("the old stage has not actually retired yet");
        assert!(recorded_stage_quota_failure(&still_full));
        fs::remove_file(stage)?;
        lock.check_recorded_stage_capacity(temp.path(), &path, 1, expanded)?;
        lock.publish_recorded(temp.path(), &path, &stage_name, b"x", expanded)?;
        assert_eq!(fs::read(&path)?, b"x");
        assert!(!pending.join(stage_name).exists());
        Ok(())
    }

    #[test]
    fn single_proposal_over_global_bytes_is_rejected_without_staging_residue() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = pending_path(temp.path());
        let body = vec![b'x'; usize::try_from(MAX_PENDING_PROPOSAL_BYTES)? + 1];

        let error = publish_new(temp.path(), &path, &body)
            .expect_err("one proposal cannot exceed the global byte quota");

        assert!(matches!(
            quota_failure(&error),
            Some(ProposalQuotaExceeded::Bytes {
                current_bytes: 0,
                incoming_bytes,
                attempted_bytes,
                max_bytes: MAX_PENDING_PROPOSAL_BYTES,
            }) if *incoming_bytes == MAX_PENDING_PROPOSAL_BYTES + 1
                && *attempted_bytes == MAX_PENDING_PROPOSAL_BYTES + 1
        ));
        assert!(!path.exists());
        let entries = fs::read_dir(temp.path().join("pending"))?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<Vec<_>>>()?;
        assert!(entries.iter().all(|name| !name.ends_with(".staged")));
        Ok(())
    }

    #[test]
    fn quota_reconciles_directory_state_after_restart_and_deletion() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::create_dir_all(temp.path().join("pending"))?;
        let mut existing = Vec::new();
        for _ in 0..MAX_PENDING_PROPOSALS {
            let path = pending_path(temp.path());
            fs::write(&path, b"existing")?;
            existing.push(path);
        }
        let rejected_path = pending_path(temp.path());
        let error = publish_new(temp.path(), &rejected_path, b"incoming")
            .expect_err("reconciled files must fill the count quota");
        assert!(matches!(
            quota_failure(&error),
            Some(ProposalQuotaExceeded::Count {
                current_count: MAX_PENDING_PROPOSALS,
                ..
            })
        ));

        fs::remove_file(existing.pop().expect("fixture has an existing proposal"))?;
        publish_new(temp.path(), &rejected_path, b"incoming")?;

        let _guard = ProposalStoreLock::acquire(&temp.path().join("pending"))?;
        assert_eq!(
            pending_proposal_usage(&temp.path().join("pending"), None)?.count,
            MAX_PENDING_PROPOSALS
        );
        Ok(())
    }

    #[test]
    fn aggregate_byte_accounting_saturates_on_overflow() {
        let error = validate_quota(
            PendingProposalUsage {
                count: 1,
                bytes: u64::MAX,
            },
            1,
        )
        .expect_err("overflowed aggregate bytes must fail closed");

        assert!(matches!(
            quota_failure(&error),
            Some(ProposalQuotaExceeded::Bytes {
                attempted_bytes: u64::MAX,
                ..
            })
        ));
    }

    #[cfg(unix)]
    fn non_utf8_active_name(index: usize, suffix: &[u8]) -> std::ffi::OsString {
        use std::os::unix::ffi::OsStringExt;

        let mut name = format!("invalid-{index:03}-").into_bytes();
        name.push(0xff);
        name.extend_from_slice(suffix);
        std::ffi::OsString::from_vec(name)
    }

    #[cfg(unix)]
    #[test]
    fn classifies_non_utf8_active_suffix_without_lossy_aliasing() {
        let active = non_utf8_active_name(0, b".json.approve.deciding");
        let inactive = non_utf8_active_name(1, b".staged");

        assert!(is_non_utf8_active_proposal_name(&active));
        assert!(!is_non_utf8_active_proposal_name(&inactive));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_active_names_are_quarantined_and_do_not_consume_quota() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pending = temp.path().join("pending");
        fs::create_dir_all(&pending)?;
        for index in 0..MAX_PENDING_PROPOSALS {
            let suffix = if index % 2 == 0 {
                b".json".as_slice()
            } else {
                b".json.approve.deciding".as_slice()
            };
            if let Err(error) = fs::write(
                pending.join(non_utf8_active_name(index, suffix)),
                b"invalid",
            ) {
                if error.raw_os_error() == Some(92) {
                    return Ok(());
                }
                return Err(error.into());
            }
        }
        let admitted = pending_path(temp.path());

        publish_new(temp.path(), &admitted, b"valid")?;

        assert!(admitted.exists());
        let mut entries = fs::read_dir(&pending)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort();
        let mut expected = vec![
            std::ffi::OsString::from(".quota.lock"),
            std::ffi::OsString::from(".coven-directory-publications"),
            std::ffi::OsString::from("quarantine"),
            admitted.file_name().unwrap().to_owned(),
        ];
        expected.sort();
        assert_eq!(entries, expected);
        // The registry remains, but successful publication leaves no pending
        // marker. Neither it nor quarantined hostile names consume quota.
        assert_eq!(
            fs::read_dir(pending.join(".coven-directory-publications"))?.count(),
            0
        );
        assert_eq!(
            fs::read_dir(pending.join("quarantine"))?.count(),
            MAX_PENDING_PROPOSALS
        );
        let _guard = ProposalStoreLock::acquire(&pending)?;
        assert_eq!(pending_proposal_usage(&pending, None)?.count, 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_active_symlink_is_quarantined_without_following_target() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let pending = temp.path().join("pending");
        fs::create_dir_all(&pending)?;
        let outside = temp.path().join("outside");
        fs::write(&outside, b"private")?;
        let hostile = pending.join(non_utf8_active_name(0, b".json"));
        if let Err(error) = symlink(&outside, &hostile) {
            if error.raw_os_error() == Some(92) {
                return Ok(());
            }
            return Err(error.into());
        }

        let admitted = pending_path(temp.path());
        publish_new(temp.path(), &admitted, b"valid")?;

        assert_eq!(fs::read(&outside)?, b"private");
        assert!(fs::symlink_metadata(&hostile).is_err());
        let quarantined = fs::read_dir(pending.join("quarantine"))?
            .next()
            .transpose()?
            .context("non-UTF-8 symlink was quarantined")?;
        assert!(fs::symlink_metadata(quarantined.path())?
            .file_type()
            .is_symlink());
        Ok(())
    }
}
