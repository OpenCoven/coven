//! Filesystem permission hardening for local archival memory state.
//!
//! Unix uses `0700` directories and `0600` files. Windows applies the
//! protected owner-only DACL that `coven-cli` sets on the Coven home, so a
//! store outside that home (`--db` / `--index`) is private too.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

#[cfg(windows)]
mod windows;

/// Ensure the directory that will contain sensitive archival memory files is private.
pub fn ensure_private_parent(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("{} has no parent directory", path.display()))?;
    ensure_private_dir(parent)
}

/// Ensure an existing sensitive file is not a symlink and, on Unix, is owned
/// by the current user. On Windows, junctions count as symlinks.
pub fn validate_existing_private_file(path: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("checking {}", path.display())),
    };
    if metadata.file_type().is_symlink() {
        anyhow::bail!("refusing to use {}: path is a symlink", path.display());
    }
    if !metadata.file_type().is_file() {
        anyhow::bail!(
            "refusing to use {}: path is not a regular file",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        check_owned_by_current_user(path, metadata.uid())?;
    }
    Ok(())
}

/// Force a sensitive file, and SQLite sidecar files if present, to be readable only by the owner.
pub fn set_private_file(path: &Path) -> Result<()> {
    restrict_file(path)?;
    for sidecar in sqlite_sidecar_paths(path) {
        // `Path::exists` follows links and reports a dangling symlink as absent,
        // which would let a planted `-wal`/`-shm` link skip validation. Ask for
        // the link itself and fail closed on anything but "not there".
        match std::fs::symlink_metadata(&sidecar) {
            Ok(_) => {
                validate_existing_private_file(&sidecar)?;
                restrict_file(&sidecar)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("checking {}", sidecar.display()))
            }
        }
    }
    Ok(())
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    validate_requested_private_dirs(path)?;

    create_private_dir_all(path)
        .with_context(|| format!("creating private memory directory {}", path.display()))?;

    for dir in private_dir_chain(path)? {
        let metadata = std::fs::symlink_metadata(&dir)
            .with_context(|| format!("checking memory directory {}", dir.display()))?;
        if metadata.file_type().is_symlink() {
            anyhow::bail!(
                "refusing to use memory directory {}: path is a symlink",
                dir.display()
            );
        }
        if !metadata.file_type().is_dir() {
            anyhow::bail!(
                "refusing to use memory directory {}: path is not a directory",
                dir.display()
            );
        }
        restrict_dir(&dir, &metadata)?;
    }

    Ok(())
}

#[cfg(unix)]
fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[cfg(windows)]
fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    // New folders inherit from their parent; `restrict_dir` then replaces
    // that with the owner-only DACL.
    std::fs::create_dir_all(path)
}

#[cfg(unix)]
fn restrict_dir(dir: &Path, metadata: &std::fs::Metadata) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    check_owned_by_current_user(dir, metadata.uid())?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("setting private permissions on {}", dir.display()))
}

#[cfg(windows)]
fn restrict_dir(dir: &Path, _metadata: &std::fs::Metadata) -> Result<()> {
    windows::set_owner_only(dir, windows::OWNER_ONLY_DIRECTORY_SDDL)
}

#[cfg(unix)]
fn restrict_file(path: &Path) -> Result<()> {
    set_file_mode(path, 0o600)
}

#[cfg(windows)]
fn restrict_file(path: &Path) -> Result<()> {
    windows::set_owner_only(path, windows::OWNER_ONLY_FILE_SDDL)
}

fn validate_requested_private_dirs(path: &Path) -> Result<()> {
    let home = dirs_next::home_dir();
    let coven_home = home.as_ref().map(|home| home.join(".coven"));

    for ancestor in path.ancestors() {
        if ancestor == path
            || ancestor.file_name().is_some_and(|name| name == ".coven")
            || coven_home
                .as_ref()
                .is_some_and(|coven_home| ancestor == coven_home)
        {
            validate_existing_private_dir(ancestor)?;
        }
    }

    Ok(())
}

fn validate_existing_private_dir(path: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("checking {}", path.display())),
    };
    if metadata.file_type().is_symlink() {
        anyhow::bail!(
            "refusing to use memory directory {}: path is a symlink",
            path.display()
        );
    }
    if !metadata.file_type().is_dir() {
        anyhow::bail!(
            "refusing to use memory directory {}: path is not a directory",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        check_owned_by_current_user(path, metadata.uid())?;
    }
    Ok(())
}

fn private_dir_chain(path: &Path) -> Result<Vec<PathBuf>> {
    let canonical = path
        .canonicalize()
        .with_context(|| format!("canonicalizing memory directory {}", path.display()))?;
    let home = dirs_next::home_dir().and_then(|home| home.canonicalize().ok());
    let coven_home = home.as_ref().map(|home| home.join(".coven"));

    let mut dirs = Vec::new();
    for ancestor in canonical.ancestors() {
        let should_harden = ancestor == canonical
            || ancestor.file_name().is_some_and(|name| name == ".coven")
            || coven_home
                .as_ref()
                .is_some_and(|coven_home| ancestor == coven_home);
        if should_harden {
            dirs.push(ancestor.to_path_buf());
        }
    }
    dirs.reverse();
    dirs.dedup();
    Ok(dirs)
}

#[cfg(unix)]
fn check_owned_by_current_user(path: &Path, owner_uid: u32) -> Result<()> {
    let euid = unsafe { libc::geteuid() };
    if owner_uid != euid {
        anyhow::bail!(
            "refusing to use {}: it is owned by uid {owner_uid}, not the current user (uid {euid})",
            path.display()
        );
    }
    Ok(())
}

#[cfg(unix)]
fn set_file_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting private permissions on {}", path.display()))
}

/// SQLite names its sidecars by appending to the exact database path bytes;
/// going through `display()` would be lossy for non-UTF-8 paths and name
/// files that never get hardened.
fn sqlite_sidecar_paths(path: &Path) -> [PathBuf; 2] {
    let sidecar = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    [sidecar("-wal"), sidecar("-shm")]
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn hardens_memory_parent_permissions() {
        let root = std::env::temp_dir().join(format!(
            "coven-memory-security-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let db = root.join(".coven/memory/archival.sqlite3");

        ensure_private_parent(&db).unwrap();

        let coven_mode = std::fs::metadata(root.join(".coven"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let memory_mode = std::fs::metadata(root.join(".coven/memory"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(coven_mode, 0o700);
        assert_eq!(memory_mode, 0o700);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_a_dangling_sidecar_symlink() {
        let root = std::env::temp_dir().join(format!(
            "coven-memory-sidecar-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("archival.sqlite3");
        std::fs::write(&db, b"").unwrap();
        let wal = root.join("archival.sqlite3-wal");
        std::os::unix::fs::symlink(root.join("missing"), &wal).unwrap();
        assert!(!wal.exists(), "precondition: the link must dangle");

        let error = set_private_file(&db).unwrap_err().to_string();
        assert!(error.contains("path is a symlink"), "{error}");

        std::fs::remove_file(&wal).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sidecar_names_keep_the_exact_database_path_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let db = Path::new(OsStr::from_bytes(b"/fixture/mem/arch\xffival.sqlite3"));
        let [wal, shm] = sqlite_sidecar_paths(db);
        assert_eq!(
            wal.as_os_str().as_bytes(),
            b"/fixture/mem/arch\xffival.sqlite3-wal"
        );
        assert_eq!(
            shm.as_os_str().as_bytes(),
            b"/fixture/mem/arch\xffival.sqlite3-shm"
        );
    }

    #[test]
    fn rejects_symlinked_coven_home() {
        let root = std::env::temp_dir().join(format!(
            "coven-memory-symlink-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let target = std::env::temp_dir().join(format!(
            "coven-memory-symlink-target-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, root.join(".coven")).unwrap();
        let db = root.join(".coven/memory/archival.sqlite3");

        let error = ensure_private_parent(&db).unwrap_err().to_string();
        assert!(error.contains("path is a symlink"), "{error}");

        std::fs::remove_file(root.join(".coven")).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(target).unwrap();
    }
}
