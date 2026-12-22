mod absent;
pub(super) use absent::Absence;
mod processes;
mod pulls;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{ensure, Context, Result};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Scope {
    repository: String,
    path: PathBuf,
    branch: String,
    heads: Vec<String>,
    #[serde(skip)]
    identity: WorktreeIdentity,
    #[serde(skip_serializing_if = "Option::is_none")]
    absence: Option<Absence>,
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(path)
        .args(args)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_NAMESPACE")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .output()
        .context("could not inspect the worktree")?;
    ensure!(
        output.status.success() && output.stderr.is_empty(),
        "worktree identity unavailable"
    );
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

#[derive(PartialEq)]
struct WorktreeIdentity {
    root: PathBuf,
    common_dir: PathBuf,
    head: String,
}

impl WorktreeIdentity {
    fn read(path: &Path, repository: &str, branch: &str) -> Result<Self> {
        let root = PathBuf::from(git(path, &["rev-parse", "--show-toplevel"])?);
        ensure!(
            path.canonicalize()? == root.canonicalize()?,
            "expected the worktree root"
        );
        let common = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        let common_dir = Path::new(&git(path, &common)?).canonicalize()?;
        verify_origin(path, repository)?;
        ensure!(
            git(path, &["symbolic-ref", "--short", "HEAD"])? == branch,
            "branch does not match the worktree"
        );
        let head = git(path, &["rev-parse", "--verify", "HEAD"])?;
        Ok(Self {
            root: root.canonicalize()?,
            common_dir,
            head,
        })
    }
}

impl Scope {
    pub(super) fn verify(
        caller: &Path,
        repository: String,
        path: PathBuf,
        branch: String,
        mut heads: Vec<String>,
        absence: Absence,
    ) -> Result<Self> {
        ensure!(pulls::repo_name(&repository), "invalid repository");
        ensure!(path.is_absolute(), "worktree must be absolute");
        let absence = absence.validate()?;
        let identity = match &absence {
            Some(request) => request.inspect(caller, &path, &repository, &branch)?,
            None => WorktreeIdentity::read(&path, &repository, &branch)?,
        };
        let caller_common = git(
            caller,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        ensure!(
            Path::new(&caller_common).canonicalize()? == identity.common_dir,
            "worktree belongs to another repository"
        );
        let head = &identity.head;
        heads.sort_unstable();
        heads.dedup();
        ensure!(heads.contains(head), "current worktree head is missing");
        for oid in &heads {
            ensure!(
                oid.len() == head.len() && oid.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid audited head"
            );
            ensure!(
                git(&identity.root, &["cat-file", "-t", oid])? == "commit",
                "audited head is not a commit"
            );
        }
        Ok(Self {
            repository,
            path,
            branch,
            heads,
            identity,
            absence,
        })
    }
}

impl Scope {
    fn sessions(&self) -> Result<Vec<serde_json::Value>> {
        let store = crate::coven_store_path_if_exists()?.context("session store unavailable")?;
        let mut db = crate::store::open_existing_store_read_only(&store)?
            .context("session store unavailable")?;
        let snapshot = db.transaction()?;
        let worktree = if self.absence.is_some() {
            self.path.clone()
        } else {
            self.path.canonicalize()?
        };
        let root = worktree.to_str().context("non-UTF-8 worktree")?;
        // Use literal component boundaries. SQL LIKE would interpret branch/worktree
        // names containing '%' or '_' as patterns and also fold ASCII case.
        let prefix = format!("{root}{}", std::path::MAIN_SEPARATOR);
        if self.absence.is_some() {
            // There is no directory left to disambiguate nested repositories.
            // Return no session identifiers or descendants for an absent path.
            let busy: bool = snapshot.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions
                 WHERE (project_root = ?1 COLLATE NOCASE
                        OR substr(project_root,1,length(?2)) = ?2 COLLATE NOCASE)
                   AND (status IS NULL OR status NOT IN ('completed','failed','killed')))",
                [root, &prefix],
                |row| row.get(0),
            )?;
            ensure!(!busy, "unresolved session at former path");
            return Ok(Vec::new());
        }
        // Never retrieve another checkout's session rows to resolve a case
        // alias. A different spelling can designate this very unit on macOS.
        let alias: bool = snapshot.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions
             WHERE (project_root = ?1 COLLATE NOCASE OR substr(project_root,1,length(?2)) = ?2 COLLATE NOCASE)
               AND project_root != ?1 COLLATE BINARY AND substr(project_root,1,length(?2)) != ?2 COLLATE BINARY)",
            [root, &prefix], |row| row.get(0),
        )?;
        ensure!(!alias, "ambiguous session root spelling");
        let mut roots = snapshot.prepare("SELECT DISTINCT project_root FROM sessions WHERE project_root = ?1 OR substr(project_root, 1, length(?2)) = ?2 ORDER BY project_root")?;
        let mut by_root = snapshot
            .prepare("SELECT id, status FROM sessions WHERE project_root = ?1 ORDER BY id")?;
        let mut sessions = Vec::new();
        for project in roots.query_map([root, &prefix], |row| row.get::<_, String>(0))? {
            let project = project?;
            let project_path = Path::new(&project);
            let resolved = project_path.canonicalize()?;
            ensure!(resolved == project_path, "ambiguous session root");
            // A nested repository or linked worktree has its own root. Never
            // retrieve its session records, even if its pathname is a descendant.
            if Path::new(&git(&resolved, &["rev-parse", "--show-toplevel"])?).canonicalize()?
                != worktree
            {
                continue;
            }
            for row in by_root.query_map([&project], |row| {
                let id: String = row.get(0)?;
                let status: String = row.get(1)?;
                Ok(serde_json::json!({"project_root": project, "id": id, "status": status}))
            })? {
                sessions.push(row?);
            }
        }
        Ok(sessions)
    }

    fn runtime(&self) -> Result<serde_json::Value> {
        let mut missing = Vec::new();
        let (process_count, occupied) = processes::observe(&self.path, self.absence.is_some())
            .unwrap_or_else(|_| {
                missing.push("processes");
                (0, false)
            });
        let processes: Vec<_> = occupied
            .then(|| serde_json::json!({"occupied":true}))
            .into_iter()
            .collect();
        let common_dir = git(
            &self.identity.root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let claims =
            crate::parallel_protocol::maintenance_claims(Path::new(&common_dir), &self.branch)
                .unwrap_or_else(|_| {
                    missing.push("claims");
                    Vec::new()
                });
        let surface = surface_claims(Path::new(&common_dir)).unwrap_or_else(|_| {
            missing.push("surfaceClaims");
            serde_json::Value::Null
        });
        let sessions = self.sessions().unwrap_or_else(|_| {
            missing.push("sessions");
            Vec::new()
        });
        Ok(
            serde_json::json!({"scope":{"repository":self.repository,"path":self.path}, "missingSources":missing, "sessions":sessions, "claims":claims, "surfaceClaims":surface, "processRecordsObserved":process_count, "processes":processes}),
        )
    }

    pub(super) fn print_report(&self) -> Result<()> {
        let mut runtime = self.runtime()?;
        let (associations, head_search) = pulls::evidence(self);
        if self.absence.is_some() {
            let current = self.runtime()?;
            for key in [
                "claims",
                "sessions",
                "surfaceClaims",
                "processes",
                "missingSources",
            ] {
                ensure!(
                    runtime[key] == current[key],
                    "runtime evidence changed during observation"
                );
            }
            runtime = current;
        }
        ensure!(
            match &self.absence {
                Some(request) => request.inspect(
                    &self.identity.root,
                    &self.path,
                    &self.repository,
                    &self.branch
                )?,
                None => WorktreeIdentity::read(&self.path, &self.repository, &self.branch)?,
            } == self.identity,
            "worktree changed during evidence collection"
        );
        let report = serde_json::json!({
            "schemaVersion": 1, "scope": self,
            "absentWorktreeVersion": 1, "commonDir":self.identity.common_dir,
            "producer": {"id":"coven", "version":env!("CARGO_PKG_VERSION")},
            "runtime": runtime,
            "associations":associations, "headSearch":head_search
        });
        println!("{}", serde_json::to_string(&report)?);
        Ok(())
    }
}

/// The consumer retains a unit whenever any non-metadata key is present.
/// Report occupancy without exposing repository-wide owner or surface names.
#[cfg(unix)]
fn surface_claims(common_dir: &Path) -> Result<serde_json::Value> {
    use rustix::fs::{open, openat, Mode, OFlags};
    use std::io::Read;
    let common = common_dir.canonicalize()?;
    ensure!(
        common.file_name() == Some(std::ffi::OsStr::new(".git")),
        "primary checkout unavailable"
    );
    let root = common.parent().context("primary checkout unavailable")?;
    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let parent = open(root, directory, Mode::empty())?;
    let empty = serde_json::json!({});
    let config = match openat(&parent, ".claude", directory, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(empty),
        Err(err) => return Err(err.into()),
    };
    let fd = match openat(
        &config,
        "claims.json",
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(empty),
        Err(err) => return Err(err.into()),
    };
    let file = std::fs::File::from(fd);
    ensure!(file.metadata()?.is_file(), "invalid surface claim ledger");
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 1024 * 1024, "surface claim ledger too large");
    let entries: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&bytes)?;
    if entries
        .keys()
        .any(|key| !matches!(key.as_str(), "_protocol" | "_updated"))
    {
        return Ok(serde_json::json!({"occupied":true}));
    }
    ensure!(
        entries.values().all(|v| v.is_string()),
        "invalid surface claim metadata"
    );
    Ok(empty)
}

#[cfg(not(unix))]
fn surface_claims(_: &Path) -> Result<serde_json::Value> {
    anyhow::bail!("verified surface claim ledger unavailable")
}

fn verify_origin(path: &Path, repository: &str) -> Result<()> {
    let remote = git(path, &["config", "--get-all", "remote.origin.url"])?;
    let slug = [
        "https://github.com/",
        "git@github.com:",
        "ssh://git@github.com/",
    ]
    .iter()
    .find_map(|prefix| remote.strip_prefix(prefix))
    .context("unrecognized repository origin")?;
    let slug = slug.strip_suffix(".git").unwrap_or(slug);
    ensure!(
        slug.eq_ignore_ascii_case(repository),
        "repository does not match the worktree origin"
    );
    Ok(())
}
