//! Read-only observation for the second phase of a guarded retirement.
use super::{git, verify_origin, WorktreeIdentity};
use anyhow::{ensure, Context, Result};
use std::{fs, io::ErrorKind, path::Path};

#[derive(Debug, clap::Args, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Absence {
    /// Exact former local tip. Requires a missing path under the primary .worktrees.
    #[arg(long, requires = "transaction")]
    absent_head: Option<String>,
    /// Caller transaction SHA-256. A correlation identifier, never authority.
    #[arg(long, requires = "absent_head")]
    transaction: Option<String>,
    /// Verify absence of the ref too, for a recorded post-delete check.
    #[arg(long, requires = "absent_head")]
    branch_deleted: bool,
}

fn missing(path: &Path) -> Result<()> {
    ensure!(
        matches!(fs::symlink_metadata(path),Err(e) if e.kind()==ErrorKind::NotFound),
        "path exists or is inaccessible"
    );
    Ok(())
}

impl Absence {
    pub(super) fn validate(self) -> Result<Option<Self>> {
        if self.absent_head.is_none() {
            ensure!(
                self.transaction.is_none() && !self.branch_deleted,
                "missing expected tip"
            );
            return Ok(None);
        }
        let digest = self.transaction.as_deref().context("missing transaction")?;
        ensure!(
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "invalid transaction digest"
        );
        Ok(Some(self))
    }

    pub(super) fn inspect(
        &self,
        caller: &Path,
        path: &Path,
        repository: &str,
        branch: &str,
    ) -> Result<WorktreeIdentity> {
        let head = self.absent_head.as_ref().context("missing expected tip")?;
        let common_dir = Path::new(&git(
            caller,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?)
        .canonicalize()?;
        let root = common_dir.parent().context("missing primary")?.to_owned();
        ensure!(
            common_dir == root.join(".git")
                && git(&root, &["rev-parse", "--absolute-git-dir"])?
                    == common_dir.to_str().context("invalid common dir")?,
            "expected primary checkout"
        );
        verify_origin(&root, repository)?;
        let width = match git(&root, &["rev-parse", "--show-object-format"])?.as_str() {
            "sha1" => 40,
            "sha256" => 64,
            _ => anyhow::bail!("unsupported object format"),
        };
        ensure!(
            head.len() == width
                && head
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "expected full commit id"
        );
        let parent = root.join(".worktrees");
        let leaf = path.file_name().context("invalid former checkout")?;
        ensure!(
            parent.is_dir()
                && parent.canonicalize()? == parent
                && parent.join(leaf).as_os_str() == path.as_os_str(),
            "expected canonical former checkout"
        );
        missing(path)?;
        ensure!(
            !matches!(branch, "main" | "master" | "__dolt_remote_info__")
                && !branch.starts_with('-'),
            "protected or invalid branch"
        );
        let reference = format!("refs/heads/{branch}");
        git(&root, &["check-ref-format", &reference])?;
        let registry = git(&root, &["worktree", "list", "--porcelain", "-z"])?;
        ensure!(registry.ends_with("\0\0"), "incomplete worktree inventory");
        let mut count = 0;
        for record in registry[..registry.len() - 2].split("\0\0") {
            let mut fields = record.split('\0');
            let registered = fields
                .next()
                .and_then(|s| s.strip_prefix("worktree "))
                .context("invalid registration")?;
            ensure!(
                !registered.eq_ignore_ascii_case(path.to_str().context("invalid path")?)
                    && Path::new(registered).is_dir(),
                "missing or matching registration"
            );
            let tip = fields
                .next()
                .and_then(|line| line.strip_prefix("HEAD "))
                .context("registration missing HEAD")?;
            ensure!(
                tip.len() == width
                    && tip.bytes().all(|b| b.is_ascii_hexdigit())
                    && !tip.bytes().all(|b| b == b'0'),
                "invalid registered HEAD"
            );
            let state = fields.next().context("missing checkout state")?;
            ensure!(
                state == "detached" || state.starts_with("branch refs/heads/"),
                "invalid checkout state"
            );
            for entry in std::iter::once(state).chain(fields) {
                ensure!(
                    !entry.eq_ignore_ascii_case(&format!("branch {reference}"))
                        && !entry.starts_with("prunable"),
                    "branch registered or registration uncertain"
                );
            }
            count += 1;
        }
        let admins = common_dir.join("worktrees");
        let entries = match fs::read_dir(&admins) {
            Ok(items) => {
                ensure!(admins.canonicalize()? == admins, "ambiguous admin root");
                let mut n = 0;
                for item in items {
                    ensure!(item?.file_type()?.is_dir(), "ambiguous admin entry");
                    n += 1;
                }
                n
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                missing(&admins)?;
                0
            }
            Err(e) => return Err(e.into()),
        };
        ensure!(count == entries + 1, "orphaned worktree metadata");
        let refs = git(
            &root,
            &[
                "for-each-ref",
                "--format=%(refname)%09%(objectname)%09%(symref)%09end",
                "refs/heads",
            ],
        )?;
        let matches: Vec<_> = refs
            .lines()
            .filter(|line| {
                line.split('\t')
                    .next()
                    .is_some_and(|name| name.eq_ignore_ascii_case(&reference))
            })
            .collect();
        if self.branch_deleted {
            ensure!(matches.is_empty(), "branch recreated");
            missing(&common_dir.join(&reference))?;
        } else {
            ensure!(
                matches == [format!("{reference}\t{head}\t\tend")],
                "branch moved, symbolic or missing"
            );
        }
        missing(path)?;
        Ok(WorktreeIdentity {
            root,
            common_dir,
            head: head.clone(),
        })
    }
}
