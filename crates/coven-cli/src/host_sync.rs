//! The daemon owns a reconciler per configured Castle. Local IPC operations never
//! transport peer bytes, and waiting for a remote transfer never holds the IPC socket.
use crate::api_response::{api_error, json_response, ApiResponse};
use anyhow::{ensure, Context, Result};
use coven_client::host::{HostConnect, HostInit, HostResolution, HostResolve, HostRun};
use coven_host::CastleId;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Component, Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use uuid::Uuid;

const POLL: Duration = Duration::from_secs(2);
const WATCH_LEASE: Duration = Duration::from_secs(8);
const MAX_COMPLETED: usize = 32;
const MAX_QUEUED: usize = 32;
/// Error codes of the two workspace refusals (#1901). Every other host
/// operation failure keeps `host_sync_failed`.
const WORKSPACE_OVERLAP: &str = "host_root_overlaps_workspace";
const WORKSPACE_UNVERIFIED: &str = "host_workspace_check_failed";
const FAILED: &str = "host_sync_failed";

/// A failed run: the code for the error envelope and the owner-facing message.
#[derive(Clone, Debug)]
struct Failure {
    code: &'static str,
    message: String,
}

impl Failure {
    fn of(error: &anyhow::Error) -> Self {
        Self {
            code: error
                .downcast_ref::<WorkspaceRefusal>()
                .map_or(FAILED, |refusal| refusal.code),
            message: format!("{error:#}"),
        }
    }
}

type Outcome = std::result::Result<Value, Failure>;

/// Castle sync writes peer-committed bytes below its root with no Ward or
/// Threads decision on the path. A familiar's workspace holds its identity and
/// Ward files, so a root may not equal, contain or lie inside one.
#[derive(Debug)]
struct WorkspaceRefusal {
    code: &'static str,
    message: String,
}

impl std::fmt::Display for WorkspaceRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WorkspaceRefusal {}

/// Components for an overlap comparison. macOS and Windows volumes ignore
/// case by default, so their components compare without it. On a
/// case-sensitive volume there, that refuses two distinct folders that differ
/// only in case, which is the safe direction.
fn comparable(path: &Path) -> Vec<std::ffi::OsString> {
    path.components()
        .map(|part| {
            let part = part.as_os_str();
            if cfg!(any(target_os = "macos", windows)) {
                part.to_string_lossy().to_lowercase().into()
            } else {
                part.to_owned()
            }
        })
        .collect()
}

fn overlap(left: &Path, right: &Path) -> bool {
    let (left, right) = (comparable(left), comparable(right));
    let shared = left.len().min(right.len());
    left[..shared] == right[..shared]
}

/// Device and inode of each existing directory from `path` upward, and whether
/// `path` itself exists (then it is first). A macOS firmlink such as
/// `/System/Volumes/Data/Users/...`, a bind mount or a second mount of the
/// same volume names one directory by two paths that `canonicalize` leaves
/// apart, so the overlap check compares identities as well as paths.
#[cfg(unix)]
fn identities(path: &Path) -> Result<(bool, Vec<(u64, u64)>)> {
    use std::os::unix::fs::MetadataExt;
    let mut chain = Vec::new();
    let mut itself = false;
    for (depth, ancestor) in path.ancestors().enumerate() {
        match std::fs::metadata(ancestor) {
            Ok(meta) => {
                itself |= depth == 0;
                chain.push((meta.dev(), meta.ino()));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("cannot read {}", ancestor.display()))
            }
        }
    }
    Ok((itself, chain))
}

#[cfg(windows)]
type FolderIdentity = (u64, [u8; 16]);

/// Volume serial number and 128-bit file ID of each existing directory from
/// `path` upward, and whether `path` itself exists (then it is first). A UNC
/// path, a mapped drive or a second mount point can name one folder by two
/// paths that `canonicalize` leaves apart (#2003). Each directory is opened
/// following reparse points, so the identity is the folder the path reaches.
/// An identity that cannot be read refuses: there is no fallback to paths.
#[cfg(windows)]
fn identities(path: &Path) -> Result<(bool, Vec<FolderIdentity>)> {
    folder_identities(path, crate::ward::windows_file_identity_from_open_file)
}

#[cfg(windows)]
fn folder_identities(
    path: &Path,
    read_identity: impl Fn(&std::fs::File) -> Result<FolderIdentity>,
) -> Result<(bool, Vec<FolderIdentity>)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let mut chain = Vec::new();
    let mut itself = false;
    for (depth, ancestor) in path.ancestors().enumerate() {
        let opened = std::fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(ancestor);
        match opened {
            Ok(file) => {
                let identity = read_identity(&file).with_context(|| {
                    format!("cannot read the folder identity of {}", ancestor.display())
                })?;
                itself |= depth == 0;
                chain.push(identity);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("cannot open {}", ancestor.display()))
            }
        }
    }
    Ok((itself, chain))
}

/// Whether `left` and `right` are the same directory, or one lies inside the
/// other, by filesystem identity rather than by path.
#[cfg(any(unix, windows))]
fn same_place(left: &Path, right: &Path) -> Result<bool> {
    let (left_exists, left_chain) = identities(left)?;
    let (right_exists, right_chain) = identities(right)?;
    Ok((right_exists && left_chain.contains(&right_chain[0]))
        || (left_exists && right_chain.contains(&left_chain[0])))
}

/// No file identity is read on other platforms, so the path comparison
/// stands alone there.
#[cfg(not(any(unix, windows)))]
fn same_place(_left: &Path, _right: &Path) -> Result<bool> {
    Ok(false)
}

/// Refuse `root` when it equals, contains or lies inside any familiar
/// workspace in this daemon's roster. The roster is read on every call, so a
/// workspace configured after a Castle was bound takes effect on the next run.
/// A roster or workspace that cannot be read or resolved refuses as well: the
/// check is never skipped.
fn refuse_workspace_overlap(root: &Path, home: &Path) -> Result<()> {
    let unverified = |error: anyhow::Error| {
        WorkspaceRefusal {
        code: WORKSPACE_UNVERIFIED,
        message: format!(
            "cannot check the Castle folder against familiar workspaces: {error:#}; fix familiars.toml and retry"
        ),
    }
    };
    let root = physical_path(root)?;
    let workspaces = crate::cockpit_sources::familiar_workspaces(home).map_err(unverified)?;
    for workspace in workspaces {
        let physical = physical_path(&workspace)
            .with_context(|| format!("familiar workspace {}", workspace.display()))
            .map_err(unverified)?;
        let same = same_place(&root, &physical)
            .with_context(|| format!("familiar workspace {}", physical.display()))
            .map_err(unverified)?;
        if same || overlap(&root, &physical) {
            return Err(WorkspaceRefusal {
                code: WORKSPACE_OVERLAP,
                message: format!(
                    "Castle folder {} overlaps the familiar workspace {}; choose a folder outside every familiar workspace",
                    root.display(),
                    physical.display()
                ),
            }
            .into());
        }
    }
    Ok(())
}

pub struct Workers {
    demo: Worker,
    named: Mutex<BTreeMap<CastleId, Arc<Worker>>>,
}

impl Workers {
    pub fn new(home: &Path) -> Self {
        Self {
            demo: Worker::new(home),
            named: Mutex::default(),
        }
    }

    pub(crate) fn stop(&self) {
        let named = self.named.lock().unwrap_or_else(|err| err.into_inner());
        self.demo.stop();
        for worker in named.values() {
            worker.stop();
        }
    }

    pub(crate) fn route(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<ApiResponse> {
        let Some(rest) = path.strip_prefix("/host/castles/") else {
            return route(&self.demo, method, path, body);
        };
        let Some((id, action)) = rest.split_once('/') else {
            return api_error(
                404,
                "not_found",
                "Expected a Castle and an operation.",
                None,
            );
        };
        let Ok(id) = id.parse::<CastleId>() else {
            return api_error(400, "invalid_request", "Invalid Castle ID.", None);
        };
        let route_path = format!("/host/{action}");
        if id.as_str() == "demo" {
            return route(&self.demo, method, &route_path, body);
        }
        let shared = &self.demo.shared;
        let initializing = method == "POST" && action == "init";
        let database = id.state_dir(&shared.state_dir).join("client.sqlite");
        if !initializing && !database.is_file() {
            return api_error(
                404,
                "not_found",
                "Castle is not initialized. Run coven host --castle NAME init.",
                None,
            );
        }
        let worker = {
            let mut named = self.named.lock().unwrap_or_else(|err| err.into_inner());
            if self.demo.jobs().stopping {
                return api_error(503, "unavailable", "The daemon is stopping.", None);
            }
            Arc::clone(named.entry(id.clone()).or_insert_with(|| {
                Arc::new(Worker::for_castle(
                    &shared.home,
                    shared.state_dir.clone(),
                    id.clone(),
                ))
            }))
        };
        let response = route(&worker, method, &route_path, body);
        if initializing && !response.as_ref().is_ok_and(|r| r.status == 200) && !database.exists() {
            let mut named = self.named.lock().unwrap_or_else(|err| err.into_inner());
            if Arc::strong_count(&worker) == 2 {
                named.remove(&id);
            }
        }
        response
    }
}

pub struct Worker {
    shared: Arc<Shared>,
}

struct Shared {
    castle: CastleId,
    home: PathBuf,
    state_dir: PathBuf,
    /// The bound Castle root, read once from the client state and again after
    /// each configuration change. Only this daemon profile can rebind it.
    root: Mutex<Option<PathBuf>>,
    jobs: Mutex<Jobs>,
    wake: Condvar,
}

impl Shared {
    /// The run-time half of the workspace refusal: every sync, resolution and
    /// watch poll passes this before the reconciler can write.
    fn refuse_workspace_overlap(&self, client: &coven_host::Client) -> Result<()> {
        let root = {
            let mut bound = self.root.lock().unwrap_or_else(|err| err.into_inner());
            match &*bound {
                Some(root) => root.clone(),
                None => {
                    let status = client.status()?;
                    let root = PathBuf::from(
                        status["root"]
                            .as_str()
                            .context("host status reported no Castle folder")?,
                    );
                    bound.insert(root).clone()
                }
            }
        };
        refuse_workspace_overlap(&root, &self.home)
    }
}

#[derive(Default)]
struct Jobs {
    running: bool,
    stopping: bool,
    configuring: bool,
    current: Option<Running>,
    pending: VecDeque<(Uuid, Task)>,
    last_sync: Option<Value>,
    completed: VecDeque<(Uuid, Outcome)>,
    watching_until: Option<Instant>,
    next_poll: Option<Instant>,
}

struct Configuration<'a>(&'a Worker);

impl Drop for Configuration<'_> {
    fn drop(&mut self) {
        let mut jobs = self.0.jobs();
        jobs.configuring = false;
        self.0.shared.wake.notify_one();
    }
}

#[derive(Copy, Clone)]
struct Running {
    id: Uuid,
    sync: bool,
}

enum Task {
    Sync,
    Resolve(HostResolve),
}

impl Task {
    fn perform(self, client: coven_host::Client) -> Result<Value> {
        let Self::Resolve(input) = self else {
            return client.sync();
        };
        match input.resolution {
            HostResolution::Local => client.resolve(&input.path, "local", None)?,
            HostResolution::Remote => client.resolve(&input.path, "remote", None)?,
            HostResolution::Merged(file) => client.resolve(&input.path, "merged", Some(&file))?,
        }
        Ok(json!({"ok": true}))
    }
}

impl Jobs {
    fn enqueue(&mut self, task: Task) -> Result<Uuid> {
        if matches!(task, Task::Sync) {
            // Sharing a sync across a queued resolution could acknowledge state
            // from before the caller's edit was applied.
            let share = match self.pending.back() {
                Some((id, Task::Sync)) => Some(*id),
                Some(_) => None,
                None => self.current.filter(|run| run.sync).map(|run| run.id),
            };
            if let Some(id) = share {
                return Ok(id);
            }
        }
        ensure!(
            self.pending.len() < MAX_QUEUED,
            "host operation queue is full; retry later"
        );
        let id = Uuid::new_v4();
        self.pending.push_back((id, task));
        Ok(id)
    }
}

fn state_dir(home: &Path) -> PathBuf {
    if let Some(dir) = std::env::var_os("COVEN_HOST_STATE").filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    let state = home.join("host");
    #[cfg(target_os = "linux")]
    if !state.join("client.sqlite").exists() {
        let default_owner = dirs_next::home_dir().filter(|owner| {
            owner
                .join(crate::paths::DEFAULT_COVEN_HOME_DIR)
                .canonicalize()
                .ok()
                .as_deref()
                == Some(home)
        });
        if let Some(legacy) =
            default_owner.map(|owner| owner.join(".local/state/coven-host/client"))
        {
            if legacy.join("client.sqlite").is_file() {
                return legacy;
            }
        }
    }
    state
}

impl Worker {
    pub fn new(home: &Path) -> Self {
        Self::with_state(home, state_dir(home))
    }

    fn with_state(home: &Path, state_dir: PathBuf) -> Self {
        Self::for_castle(home, state_dir, CastleId::default())
    }

    fn for_castle(home: &Path, state_dir: PathBuf, castle: CastleId) -> Self {
        Self {
            shared: Arc::new(Shared {
                castle,
                home: home.to_owned(),
                state_dir,
                root: Mutex::default(),
                jobs: Mutex::default(),
                wake: Condvar::new(),
            }),
        }
    }

    fn jobs(&self) -> MutexGuard<'_, Jobs> {
        self.shared
            .jobs
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn client(&self) -> Result<coven_host::Client> {
        ensure!(
            self.shared.state_dir.is_absolute(),
            "daemon host state must be an absolute path"
        );
        Ok(
            coven_host::Client::for_profile(&self.shared.state_dir, &self.shared.home)
                .for_castle(&self.shared.castle),
        )
    }

    fn configure(&self, apply: impl FnOnce() -> Result<()>) -> Result<()> {
        let _configuration = {
            let mut jobs = self.jobs();
            ensure!(
                !jobs.stopping
                    && !jobs.configuring
                    && jobs.current.is_none()
                    && jobs.pending.is_empty(),
                "host operation in progress; retry afterward"
            );
            jobs.configuring = true;
            Configuration(self)
        };
        // Filesystem and database operations can block. Keep the queue mutex
        // available for ticket polling and the daemon's bounded shutdown.
        let applied = apply();
        // The operation may have bound a root, or failed part-way through
        // doing so. Read it again before the next run either way.
        *self
            .shared
            .root
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = None;
        applied?;
        let mut jobs = self.jobs();
        jobs.last_sync = None;
        jobs.next_poll = Some(Instant::now());
        Ok(())
    }

    fn schedule(&self, task: Option<Task>) -> Result<Value> {
        self.client()?;
        let now = Instant::now();
        let mut jobs = self.jobs();
        ensure!(!jobs.stopping, "daemon is stopping");
        let id = if let Some(task) = task {
            Some(jobs.enqueue(task)?)
        } else {
            if jobs.watching_until.is_none_or(|until| until <= now) {
                jobs.next_poll = Some(now);
            }
            jobs.watching_until = Some(now + WATCH_LEASE);
            None
        };
        if !jobs.running {
            let shared = Arc::clone(&self.shared);
            if let Err(err) = std::thread::Builder::new()
                .name("coven-host-sync".into())
                .spawn(move || reconcile(&shared))
            {
                jobs.pending.clear();
                jobs.watching_until = None;
                return Err(err.into());
            }
            jobs.running = true;
        }
        self.shared.wake.notify_one();
        Ok(match id {
            Some(id) => json!(HostRun { id: id.to_string() }),
            None => jobs
                .last_sync
                .clone()
                .unwrap_or_else(|| json!({"phase": "syncing"})),
        })
    }

    pub(crate) fn stop(&self) {
        self.jobs().stopping = true;
        self.shared.wake.notify_all();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn reconcile(shared: &Shared) {
    let mut backoff = POLL;
    let mut jobs = shared.jobs.lock().unwrap_or_else(|err| err.into_inner());
    loop {
        let now = Instant::now();
        if jobs.stopping {
            jobs.running = false;
            return;
        }
        if jobs.configuring {
            jobs = shared
                .wake
                .wait(jobs)
                .unwrap_or_else(|err| err.into_inner());
            continue;
        }
        let (id, task) = match jobs.pending.pop_front() {
            Some(job) => job,
            None if jobs.watching_until.is_some_and(|until| until > now) => {
                let wait = jobs
                    .next_poll
                    .unwrap_or(now)
                    .min(jobs.watching_until.unwrap_or(now));
                if wait > now {
                    (jobs, _) = shared
                        .wake
                        .wait_timeout(jobs, wait - now)
                        .unwrap_or_else(|err| err.into_inner());
                    continue;
                }
                (Uuid::new_v4(), Task::Sync)
            }
            None => {
                jobs.running = false;
                return;
            }
        };
        let is_sync = matches!(task, Task::Sync);
        jobs.current = Some(Running { id, sync: is_sync });
        drop(jobs);
        let outcome = std::panic::catch_unwind(|| {
            let client = coven_host::Client::for_profile(&shared.state_dir, &shared.home)
                .for_castle(&shared.castle);
            shared.refuse_workspace_overlap(&client)?;
            task.perform(client)
        })
        .map_err(|_| Failure {
            code: FAILED,
            message: "host worker panicked; inspect status before retrying".to_owned(),
        })
        .and_then(|result| result.map_err(|err| Failure::of(&err)));
        jobs = shared.jobs.lock().unwrap_or_else(|err| err.into_inner());
        jobs.current = None;
        if is_sync {
            let offline = outcome
                .as_ref()
                .is_ok_and(|value| value["phase"] == "offline");
            jobs.last_sync = Some(match &outcome {
                Ok(value) => value.clone(),
                Err(error) if error.code == FAILED => {
                    json!({"phase":"needs attention","error":error.message})
                }
                Err(error) => {
                    json!({"phase":"needs attention","error":error.message,"code":error.code})
                }
            });
            jobs.next_poll = Some(Instant::now() + if offline { backoff } else { POLL });
            backoff = if offline {
                (backoff * 2).min(Duration::from_secs(30))
            } else {
                POLL
            };
        }
        if !is_sync && outcome.is_ok() {
            jobs.last_sync = None;
            jobs.next_poll = Some(Instant::now());
        }
        if jobs.completed.len() == MAX_COMPLETED {
            jobs.completed.pop_front();
        }
        jobs.completed.push_back((id, outcome));
    }
}

fn decode<T: DeserializeOwned>(body: Option<&str>) -> Result<T> {
    Ok(serde_json::from_str(body.unwrap_or("{}"))?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

fn absolute(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute() && !path.components().any(|p| p == Component::ParentDir),
        "expected an absolute path without parent traversal"
    );
    Ok(())
}

fn physical_path(path: &Path) -> Result<PathBuf> {
    absolute(path)?;
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let parent = path.parent().context("path has no existing parent")?;
            Ok(physical_path(parent)?.join(path.file_name().context("invalid file name")?))
        }
        Err(err) => Err(err.into()),
    }
}

fn dispatch(worker: &Worker, method: &str, route: &str, body: Option<&str>) -> Result<Value> {
    let client = worker.client()?;
    match (method, route) {
        ("POST", "/host/init") => {
            let input: HostInit = decode(body)?;
            let root = physical_path(&input.root)?;
            let home = physical_path(&worker.shared.home)?;
            ensure!(
                !root.starts_with(&home) && !home.starts_with(&root) && !same_place(&root, &home)?,
                "keep the daemon home and Castle folder separate"
            );
            refuse_workspace_overlap(&input.root, &worker.shared.home)?;
            worker.configure(|| client.initialize(&input.root))?;
        }
        ("POST", "/host/connect") => {
            let input: HostConnect = decode(body)?;
            absolute(&input.token_file)?;
            worker.configure(|| client.connect(&input.url, &input.token_file))?;
        }
        ("POST", "/host/resolve") => {
            let input: HostResolve = decode(body)?;
            if let HostResolution::Merged(file) = &input.resolution {
                absolute(file)?;
            }
            coven_host::validate_path(&input.path)?;
            return worker.schedule(Some(Task::Resolve(input)));
        }
        ("POST", "/host/sync" | "/host/watch") => {
            decode::<Empty>(body)?;
            return worker.schedule((route == "/host/sync").then_some(Task::Sync));
        }
        ("GET", "/host/status") => {
            decode::<Empty>(body)?;
            return client.status();
        }
        _ => anyhow::bail!("unrecognized host operation"),
    }
    Ok(json!({"ok": true}))
}

pub(crate) fn route(
    worker: &Worker,
    method: &str,
    route: &str,
    body: Option<&str>,
) -> Result<ApiResponse> {
    let expected = match route {
        "/host/status" => "GET",
        "/host/init" | "/host/connect" | "/host/resolve" | "/host/sync" | "/host/watch"
        | "/host/result" => "POST",
        _ => return api_error(404, "not_found", "Unknown host operation.", None),
    };
    if method != expected {
        return api_error(
            405,
            "method_not_allowed",
            "Unsupported method for this host operation.",
            None,
        );
    }
    if route == "/host/result" {
        let Ok(id) = decode::<HostRun>(body).and_then(|run| Ok(Uuid::parse_str(&run.id)?)) else {
            return api_error(400, "invalid_request", "Expected a host run id.", None);
        };
        let jobs = worker.jobs();
        if jobs.current.is_some_and(|run| run.id == id)
            || jobs.pending.iter().any(|(pending, _)| *pending == id)
        {
            return json_response(202, &Value::Null);
        }
        return match jobs.completed.iter().find(|(previous, _)| *previous == id) {
            Some((_, Ok(outcome))) => json_response(200, outcome),
            Some((_, Err(error))) => api_error(409, error.code, &error.message, None),
            None => api_error(404, "not_found", "Unknown or expired host run.", None),
        };
    }
    match dispatch(worker, method, route, body) {
        Ok(value) => json_response(
            if matches!(route, "/host/sync" | "/host/resolve") {
                202
            } else {
                200
            },
            &value,
        ),
        Err(error) if error.is::<serde_json::Error>() => {
            api_error(400, "invalid_request", &error.to_string(), None)
        }
        Err(error) => {
            let failure = Failure::of(&error);
            api_error(409, failure.code, &failure.message, None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon profile with one familiar whose workspace lies outside the
    /// daemon home, as `familiars.toml` allows.
    struct Profile {
        _temp: tempfile::TempDir,
        base: PathBuf,
        home: PathBuf,
        workspace: PathBuf,
    }

    impl Profile {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let home = base.join("daemon");
            std::fs::create_dir(&home).unwrap();
            let workspace = base.join("familiars").join("sage");
            std::fs::create_dir_all(&workspace).unwrap();
            std::fs::write(workspace.join("SOUL.md"), b"owner soul").unwrap();
            Self {
                _temp: temp,
                base,
                home,
                workspace,
            }
        }

        fn workers(&self) -> Workers {
            Workers {
                demo: Worker::with_state(&self.home, self.home.join("host")),
                named: Mutex::default(),
            }
        }

        /// Replace the roster: one familiar per workspace.
        fn configure(&self, workspaces: &[&Path]) {
            let mut roster = String::new();
            for (index, workspace) in workspaces.iter().enumerate() {
                // A TOML literal string keeps Windows separators as they are.
                roster.push_str(&format!(
                    "[[familiar]]\nid = \"familiar-{index}\"\nworkspace = '{}'\n\n",
                    workspace.display()
                ));
            }
            std::fs::write(self.home.join("familiars.toml"), roster).unwrap();
        }

        fn init(&self, workers: &Workers, route: &str, root: &Path) -> ApiResponse {
            let body = json!({ "root": root }).to_string();
            workers.route("POST", route, Some(&body)).unwrap()
        }

        /// Submit a run and wait for its result.
        fn run(&self, workers: &Workers, route: &str, body: Option<&str>) -> ApiResponse {
            let ticket = workers.route("POST", route, body).unwrap();
            assert_eq!(ticket.status, 202, "{}", ticket.body);
            let result = route.rsplit_once('/').unwrap().0.to_owned() + "/result";
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let response = workers.route("POST", &result, Some(&ticket.body)).unwrap();
                if response.status != 202 {
                    return response;
                }
                assert!(Instant::now() < deadline, "host run never finished");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn code(response: &ApiResponse) -> String {
        serde_json::from_str::<Value>(&response.body).unwrap()["error"]["code"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// Every path under `root`, with file contents, in a stable order.
    fn tree(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        fn walk(dir: &Path, out: &mut Vec<(PathBuf, Option<Vec<u8>>)>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            entries.sort();
            for path in entries {
                if path.is_dir() {
                    out.push((path.clone(), None));
                    walk(&path, out);
                } else {
                    out.push((path.clone(), Some(std::fs::read(&path).unwrap())));
                }
            }
        }
        let mut out = Vec::new();
        if root.is_dir() {
            walk(root, &mut out);
        }
        out
    }

    #[test]
    fn init_refuses_a_root_that_equals_contains_or_lies_inside_a_familiar_workspace() {
        let profile = Profile::new();
        profile.configure(&[&profile.workspace]);
        let workers = profile.workers();
        let mut refused = vec![
            ("equal", profile.workspace.clone()),
            ("containing", profile.base.join("familiars")),
            ("inside", profile.workspace.join("notes")),
            (
                "inside, deeper",
                profile.workspace.join("a").join("b").join("castle"),
            ),
        ];
        #[cfg(any(target_os = "macos", windows))]
        refused.push((
            "equal, other case",
            profile.base.join("FAMILIARS").join("Sage"),
        ));
        #[cfg(unix)]
        {
            let link = profile.base.join("link-to-workspace");
            std::os::unix::fs::symlink(&profile.workspace, &link).unwrap();
            refused.push(("a link to it", link.clone()));
            refused.push(("inside through a link", link.join("castle")));
        }
        let before = tree(&profile.base);
        for (case, root) in &refused {
            for route in ["/host/init", "/host/castles/research/init"] {
                let response = profile.init(&workers, route, root);
                assert_eq!(response.status, 409, "{case}: {}", response.body);
                assert_eq!(
                    code(&response),
                    WORKSPACE_OVERLAP,
                    "{case}: {}",
                    response.body
                );
            }
        }
        assert_eq!(
            tree(&profile.base),
            before,
            "a refused init wrote something"
        );
        assert!(!profile.home.join("host").exists());

        // A root that shares only a name prefix with the workspace is separate.
        for (route, root) in [
            ("/host/init", profile.base.join("Coven")),
            (
                "/host/castles/research/init",
                profile.base.join("familiars-archive"),
            ),
        ] {
            let response = profile.init(&workers, route, &root);
            assert_eq!(response.status, 200, "{}", response.body);
            assert!(root.join("Castles").is_dir());
        }
        assert_eq!(
            std::fs::read(profile.workspace.join("SOUL.md")).unwrap(),
            b"owner soul"
        );
    }

    /// A firmlink names one directory by a second path that `canonicalize`
    /// leaves unchanged, so only an identity comparison sees the overlap.
    #[cfg(target_os = "macos")]
    #[test]
    fn init_refuses_a_root_that_reaches_a_workspace_or_the_home_through_a_firmlink() {
        let profile = Profile::new();
        profile.configure(&[&profile.workspace]);
        let workers = profile.workers();
        let alias =
            |path: &Path| Path::new("/System/Volumes/Data").join(path.strip_prefix("/").unwrap());
        let workspace = alias(&profile.workspace);
        assert!(
            workspace.is_dir(),
            "no firmlink alias at {}",
            workspace.display()
        );
        assert_eq!(workspace.canonicalize().unwrap(), workspace);
        let refused = [
            ("equal", workspace.clone()),
            ("inside", workspace.join("castle")),
            ("containing", alias(&profile.base.join("familiars"))),
        ];
        let before = tree(&profile.base);
        for (case, root) in &refused {
            for route in ["/host/init", "/host/castles/research/init"] {
                let response = profile.init(&workers, route, root);
                assert_eq!(response.status, 409, "{case}: {}", response.body);
                assert_eq!(
                    code(&response),
                    WORKSPACE_OVERLAP,
                    "{case}: {}",
                    response.body
                );
            }
        }
        for route in ["/host/init", "/host/castles/research/init"] {
            let home = profile.init(&workers, route, &alias(&profile.home).join("castle"));
            assert_eq!(home.status, 409, "{}", home.body);
            assert_eq!(code(&home), FAILED);
            assert!(
                home.body
                    .contains("keep the daemon home and Castle folder separate"),
                "{}",
                home.body
            );
        }
        assert_eq!(
            tree(&profile.base),
            before,
            "a refused init wrote something"
        );

        // A separate folder reached through the firmlink still binds.
        let root = alias(&profile.base.join("Coven"));
        let response = profile.init(&workers, "/host/init", &root);
        assert_eq!(response.status, 200, "{}", response.body);
    }

    #[cfg(windows)]
    #[test]
    fn unreadable_folder_identity_refuses_even_for_an_existing_ancestor() {
        let profile = Profile::new();
        for root in [profile.workspace.clone(), profile.workspace.join("missing")] {
            let error = folder_identities(&root, |_| {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into())
            })
            .unwrap_err();
            assert!(error
                .to_string()
                .contains("cannot read the folder identity"));
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
    }

    /// The administrative share names a local folder by a UNC path that
    /// `canonicalize` keeps apart from its drive-letter path, so only an
    /// identity comparison sees the overlap (#2003).
    #[cfg(windows)]
    #[test]
    fn init_refuses_a_root_that_reaches_a_workspace_or_the_home_through_a_unc_path() {
        let profile = Profile::new();
        profile.configure(&[&profile.workspace]);
        let workers = profile.workers();
        let alias = |path: &Path| {
            let text = path.to_str().unwrap();
            let text = text.strip_prefix(r"\\?\").unwrap_or(text);
            let (drive, rest) = text.split_once(r":\").unwrap();
            PathBuf::from(format!(r"\\localhost\{drive}$\{rest}"))
        };
        let workspace = alias(&profile.workspace);
        assert!(
            workspace.is_dir(),
            "the administrative share does not reach {}",
            workspace.display()
        );
        // Reading a unique marker independently confirms the share target
        // before comparing the IDs reported through the two namespaces.
        let marker = Uuid::new_v4().to_string();
        std::fs::write(profile.workspace.join("marker"), marker.as_bytes()).unwrap();
        assert_eq!(
            std::fs::read(workspace.join("marker")).unwrap(),
            marker.as_bytes()
        );
        let local = identities(&profile.workspace).unwrap();
        let shared = identities(&workspace).unwrap();
        assert!(local.0 && shared.0);
        assert_eq!(
            local.1[0], shared.1[0],
            "SMB reports a different folder identity"
        );
        // Record what `canonicalize` does with the alias: if it resolved it to
        // the drive-letter path, the path comparison alone would catch it.
        assert_ne!(
            workspace.canonicalize().unwrap(),
            profile.workspace,
            "canonicalize resolves the UNC alias"
        );
        let refused = [
            ("equal", workspace.clone()),
            ("inside", workspace.join("castle")),
            ("containing", alias(&profile.base.join("familiars"))),
        ];
        let before = tree(&profile.base);
        for (case, root) in &refused {
            for route in ["/host/init", "/host/castles/research/init"] {
                let response = profile.init(&workers, route, root);
                assert_eq!(response.status, 409, "{case}: {}", response.body);
                assert_eq!(
                    code(&response),
                    WORKSPACE_OVERLAP,
                    "{case}: {}",
                    response.body
                );
            }
        }
        for route in ["/host/init", "/host/castles/research/init"] {
            let home = profile.init(&workers, route, &alias(&profile.home).join("castle"));
            assert_eq!(home.status, 409, "{}", home.body);
            assert_eq!(code(&home), FAILED);
            assert!(
                home.body
                    .contains("keep the daemon home and Castle folder separate"),
                "{}",
                home.body
            );
        }
        assert_eq!(
            tree(&profile.base),
            before,
            "a refused init wrote something"
        );

        // A separate folder reached through the share still binds.
        let root = alias(&profile.base.join("Coven"));
        let response = profile.init(&workers, "/host/init", &root);
        assert_eq!(response.status, 200, "{}", response.body);
    }

    #[test]
    fn the_daemon_home_refusal_keeps_its_code_and_message() {
        let profile = Profile::new();
        profile.configure(&[&profile.workspace]);
        let workers = profile.workers();
        for root in [
            profile.home.clone(),
            profile.home.join("castle"),
            profile.base.clone(),
        ] {
            let response = profile.init(&workers, "/host/init", &root);
            assert_eq!(response.status, 409, "{}", response.body);
            assert_eq!(code(&response), "host_sync_failed");
            assert!(
                response
                    .body
                    .contains("keep the daemon home and Castle folder separate"),
                "{}",
                response.body
            );
        }
        // A familiar without an explicit workspace lives under the daemon
        // home, which that refusal already covers.
        std::fs::write(
            profile.home.join("familiars.toml"),
            "[[familiar]]\nid = \"sage\"\n",
        )
        .unwrap();
        let response = profile.init(
            &workers,
            "/host/init",
            &profile.home.join("familiars").join("sage"),
        );
        assert_eq!(code(&response), "host_sync_failed", "{}", response.body);
    }

    #[test]
    fn a_roster_that_cannot_be_read_refuses_the_root_instead_of_skipping_the_check() {
        let profile = Profile::new();
        std::fs::write(profile.home.join("familiars.toml"), "[[familiar]\nid = ").unwrap();
        let workers = profile.workers();
        let root = profile.base.join("Coven");
        let response = profile.init(&workers, "/host/init", &root);
        assert_eq!(response.status, 409, "{}", response.body);
        assert_eq!(code(&response), WORKSPACE_UNVERIFIED, "{}", response.body);
        assert!(!root.exists());
        // A relative workspace cannot be compared with an absolute root.
        std::fs::write(
            profile.home.join("familiars.toml"),
            "[[familiar]]\nid = \"sage\"\nworkspace = 'relative/sage'\n",
        )
        .unwrap();
        let response = profile.init(&workers, "/host/init", &root);
        assert_eq!(code(&response), WORKSPACE_UNVERIFIED, "{}", response.body);
        assert!(!root.exists());
    }

    #[test]
    fn a_workspace_configured_after_binding_blocks_sync_resolve_watch_and_rebinding() {
        let profile = Profile::new();
        let workers = profile.workers();
        let root = profile.base.join("Coven");
        for route in ["/host/init", "/host/castles/research/init"] {
            let response = profile.init(&workers, route, &root);
            assert_eq!(response.status, 200, "{}", response.body);
        }
        // Without an overlap a run reaches the reconciler, which reports the
        // missing peer in its own words.
        let unconnected = profile.run(&workers, "/host/sync", None);
        assert_ne!(
            code(&unconnected),
            WORKSPACE_OVERLAP,
            "{}",
            unconnected.body
        );

        let inside = root.join("Castles").join("demo").join("files").join("sage");
        let cases: [(&str, &Path); 3] = [
            ("workspace inside the Castle folder", &inside),
            ("workspace equal to the Castle folder", &root),
            ("workspace containing the Castle folder", &profile.base),
        ];
        for (case, workspace) in cases {
            profile.configure(&[&profile.workspace, workspace]);
            let before = tree(&root);
            for prefix in ["/host", "/host/castles/research"] {
                let sync = profile.run(&workers, &format!("{prefix}/sync"), None);
                assert_eq!(sync.status, 409, "{case}: {}", sync.body);
                assert_eq!(code(&sync), WORKSPACE_OVERLAP, "{case}: {}", sync.body);
                let resolve = profile.run(
                    &workers,
                    &format!("{prefix}/resolve"),
                    Some(r#"{"path":"files/note","resolution":"local"}"#),
                );
                assert_eq!(
                    code(&resolve),
                    WORKSPACE_OVERLAP,
                    "{case}: {}",
                    resolve.body
                );
                let rebind = profile.init(&workers, &format!("{prefix}/init"), &root);
                assert_eq!(code(&rebind), WORKSPACE_OVERLAP, "{case}: {}", rebind.body);
            }
            assert_eq!(tree(&root), before, "{case}: a refused run wrote something");
        }

        // Removing the overlap lifts the refusal without a restart.
        profile.configure(&[&profile.workspace]);
        let cleared = profile.run(&workers, "/host/sync", None);
        assert_ne!(code(&cleared), WORKSPACE_OVERLAP, "{}", cleared.body);
        assert_eq!(cleared.body, unconnected.body);

        // A watcher sees the same typed refusal in the reconciliation result.
        // This comes last: a watch lease keeps polling, and a later sync
        // ticket could share a poll that read the roster before a change.
        profile.configure(&[&inside]);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let watch = workers.route("POST", "/host/watch", None).unwrap();
            assert_eq!(watch.status, 200, "{}", watch.body);
            let result: Value = serde_json::from_str(&watch.body).unwrap();
            if result["code"] == WORKSPACE_OVERLAP {
                assert_eq!(result["phase"], "needs attention");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "watch never reported the refusal: {result}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        workers.stop();
    }

    #[test]
    fn named_routes_isolate_tickets_and_reopen_the_same_profile_root() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let home = base.join("daemon");
        let workers = || Workers {
            demo: Worker::with_state(&home, home.join("host")),
            named: Mutex::default(),
        };
        let first = workers();
        let root = json!({"root": base.join("Coven")}).to_string();
        assert_eq!(
            first
                .route("GET", "/host/castles/research/status", None)
                .unwrap()
                .status,
            404
        );
        assert!(!home.exists());
        for path in ["/host/init", "/host/castles/research/init"] {
            let response = first.route("POST", path, Some(&root)).unwrap();
            assert_eq!(response.status, 200, "{}", response.body);
        }
        let ticket = first
            .route("POST", "/host/castles/research/sync", None)
            .unwrap();
        assert_eq!(ticket.status, 202);
        assert_eq!(
            first
                .route("POST", "/host/result", Some(&ticket.body))
                .unwrap()
                .status,
            404
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let result = first
                .route("POST", "/host/castles/research/result", Some(&ticket.body))
                .unwrap();
            if result.status != 202 {
                assert_ne!(result.status, 404, "named ticket disappeared");
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(first);
        let restarted = workers();
        for (name, path) in [
            ("demo", "/host/status"),
            ("research", "/host/castles/research/status"),
        ] {
            let status = restarted.route("GET", path, None).unwrap();
            assert_eq!(status.status, 200, "{}", status.body);
            assert_eq!(
                serde_json::from_str::<Value>(&status.body).unwrap()["castle"],
                name
            );
        }
    }

    #[test]
    fn castle_ownership_survives_daemon_restart() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("castle");
        let worker = |name: &str| {
            let home = base.join(name);
            Worker::with_state(&home, home.join("host"))
        };
        let init = |worker: &Worker| {
            let body = json!({"root": root}).to_string();
            dispatch(worker, "POST", "/host/init", Some(&body))
        };
        let owner = worker("owner");
        let competitor = worker("competitor");
        init(&owner).unwrap();
        assert!(
            init(&competitor).is_err(),
            "second profile claimed live root"
        );
        drop(owner);
        assert!(
            init(&competitor).is_err(),
            "second profile claimed stopped root"
        );
        init(&worker("owner")).unwrap();
    }

    #[test]
    fn shutdown_stays_available_while_host_configuration_is_blocked() {
        use std::sync::mpsc;

        let temp = tempfile::tempdir().unwrap();
        let worker = Arc::new(Worker::new(temp.path()));
        let (entered, configuring) = mpsc::channel();
        let (resume, blocked) = mpsc::channel();
        let config_worker = Arc::clone(&worker);
        let config = std::thread::spawn(move || {
            config_worker.configure(|| {
                entered.send(()).unwrap();
                blocked.recv().unwrap();
                Ok(())
            })
        });
        configuring.recv().unwrap();

        let (shutdown, stopped) = mpsc::channel();
        let stop = std::thread::spawn(move || {
            worker.stop();
            shutdown.send(()).unwrap();
        });
        // The daemon has a two-second shutdown budget even when file I/O stalls.
        let completed = stopped.recv_timeout(Duration::from_secs(2));
        resume.send(()).unwrap();
        config.join().unwrap().unwrap();
        stop.join().unwrap();
        assert!(
            completed.is_ok(),
            "host configuration blocked daemon shutdown"
        );
    }

    #[test]
    fn resolutions_are_distinct_and_fence_sync_coalescing() {
        let active = Uuid::new_v4();
        let mut jobs = Jobs {
            current: Some(Running {
                id: active,
                sync: true,
            }),
            ..Jobs::default()
        };
        assert_eq!(jobs.enqueue(Task::Sync).unwrap(), active);
        let first = jobs
            .enqueue(Task::Resolve(HostResolve {
                path: "files/note".into(),
                resolution: HostResolution::Local,
            }))
            .unwrap();
        let second = jobs
            .enqueue(Task::Resolve(HostResolve {
                path: "files/note".into(),
                resolution: HostResolution::Remote,
            }))
            .unwrap();
        assert_ne!(first, second);
        let final_sync = jobs.enqueue(Task::Sync).unwrap();
        assert_ne!(final_sync, active);
        assert_eq!(final_sync, jobs.enqueue(Task::Sync).unwrap());
        assert_eq!(
            jobs.pending.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [first, second, final_sync]
        );
    }

    #[test]
    fn tcp_refuses_the_whole_host_route_family_before_opening_state() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("missing-profile");
        for (method, path) in [
            ("POST", "/api/v1/host/init"),
            ("POST", "/api/v1/host/connect"),
            ("POST", "/api/v1/host/sync"),
            ("POST", "/api/v1/host/result"),
            ("GET", "/api/v1/host/status"),
            ("GET", "/api/v1/host/castles/research/status"),
            ("POST", "/api/v1/host/watch"),
            ("POST", "/api/v1/host/resolve"),
        ] {
            let response = crate::api::handle_request_with_runtime_and_authority(
                method,
                path,
                &home,
                None,
                Some("{}"),
                &crate::api::NoopSessionRuntime,
                crate::api::RequestAuthority::Tcp,
            )
            .unwrap();
            assert_eq!(response.status, 403);
            assert!(response.body.contains("owner_local_required"));
        }
        assert!(!home.exists());
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_sync_tickets_share_the_inflight_run_and_return_its_result() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
            os::unix::fs::PermissionsExt,
            sync::mpsc,
        };
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let home = base.join("daemon");
        std::fs::create_dir(&home).unwrap();
        let worker = Worker::with_state(&home, home.join("host"));
        let client = worker.client().unwrap();
        let root = base.join("folder");
        client.initialize(&root).unwrap();
        let token = base.join("access");
        std::fs::write(
            &token,
            format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
        )
        .unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        client
            .connect(
                &format!("http://{}", listener.local_addr().unwrap()),
                &token,
            )
            .unwrap();
        let (started, at_peer) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut first = [0u8; 3];
            stream.read_exact(&mut first).unwrap();
            assert_eq!(&first, b"GET");
            started.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(15)).unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
        });
        let first = worker.schedule(Some(Task::Sync)).unwrap();
        at_peer.recv_timeout(Duration::from_secs(15)).unwrap();
        assert_eq!(worker.schedule(Some(Task::Sync)).unwrap(), first);
        let body = first.to_string();
        assert_eq!(
            route(&worker, "POST", "/host/result", Some(&body))
                .unwrap()
                .status,
            202
        );
        release.send(()).unwrap();
        peer.join().unwrap();
        let start = Instant::now();
        loop {
            let result = route(&worker, "POST", "/host/result", Some(&body)).unwrap();
            if result.status != 202 {
                assert_eq!(result.status, 200, "{}", result.body);
                let value: Value = serde_json::from_str(&result.body).unwrap();
                assert_ne!(value["phase"], "synced");
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "run did not finish"
            );
            std::thread::yield_now();
        }
    }
}
