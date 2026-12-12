//! The path locates a checkout. Only a matching live directory identity may
//! consume its enrollment, including after the daemon has restarted.
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use rusqlite::Connection;

use super::{ProjectError, Result};

pub(super) struct Checkout {
    pub path: String,
    pub identity: Vec<u8>,
}

impl Checkout {
    pub fn for_enrollment(conn: &Connection, root: &Path) -> Result<Self> {
        Self::open(conn, root)?.ok_or(ProjectError::Invalid(
            "Project root must be an existing directory",
        ))
    }

    pub fn open(conn: &Connection, requested: &Path) -> Result<Option<Self>> {
        let text = requested
            .to_str()
            .ok_or(ProjectError::Invalid("Project root must be UTF-8"))?;
        if !requested.is_absolute() || text.len() > 4096 || text.chars().any(char::is_control) {
            return Err(ProjectError::Invalid("Project root must be an absolute path of at most 4096 UTF-8 bytes without control characters"));
        }
        let canonical = match crate::project::canonical_project_root(requested) {
            Ok(path) => path,
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                return Ok(None)
            }
            Err(_) => return Err(ProjectError::Invalid("Project root cannot be resolved")),
        };
        let path = canonical
            .to_str()
            .filter(|path| path.len() <= 4096 && !path.chars().any(char::is_control))
            .ok_or(ProjectError::Invalid(
                "canonical Project root is not a supported path",
            ))?;
        let directory = match open_directory(&canonical) {
            Ok(file) => file,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.kind() == io::ErrorKind::NotADirectory =>
            {
                return Ok(None)
            }
            Err(_) => {
                return Err(ProjectError::Invalid(
                    "Project root cannot be opened as a directory",
                ))
            }
        };
        if !directory
            .metadata()
            .map_err(|_| ProjectError::Invalid("Project root metadata is unavailable"))?
            .is_dir()
        {
            return Ok(None);
        }
        let identity = fingerprint(&directory)?;
        // Use object identity for protected directories as well. This prevents
        // a case alias or a symlink to a protected directory from enrolling it.
        check_protected(conn, &canonical, &directory)?;
        Ok(Some(Self {
            path: path.to_owned(),
            identity,
        }))
    }
}

fn check_protected(conn: &Connection, root: &Path, directory: &File) -> Result<()> {
    if root.parent().is_none() {
        return Err(ProjectError::Invalid(
            "a filesystem root cannot be enrolled as a Project checkout",
        ));
    }
    let root_number = file_number(directory)?;
    let mut protected = Vec::new();
    if let Some(store_home) = conn
        .path()
        .filter(|path| !path.is_empty())
        .and_then(|path| Path::new(path).parent())
    {
        refuse_enclosing_home(root, &root_number, store_home)?;
        protected.push(store_home.to_owned());
    }
    if let Some(home) = dirs_next::home_dir() {
        refuse_enclosing_home(root, &root_number, &home)?;
        protected.extend(
            crate::project::OWNER_PROTECTED
                .iter()
                .map(|name| home.join(name)),
        );
    }
    guard_directory_ancestors(root, protected)
}

// A checkout may live under the owner's home, but it cannot be the home
// itself or a directory that encloses the home or the daemon's state.
fn refuse_enclosing_home(root: &Path, root_number: &[u8], home: &Path) -> Result<()> {
    let unavailable =
        |_| ProjectError::Invalid("the protected home directory could not be verified");
    let enclosing = || {
        Err(ProjectError::Invalid(
            "a Project checkout cannot enclose the owner or daemon home",
        ))
    };
    let number_of = |path: &Path| {
        let metadata = fs::metadata(path)
            .map_err(|_| ProjectError::Invalid("a protected ancestor could not be verified"))?;
        directory_number(path, &metadata)
    };
    let home = crate::project::canonical_project_root(home).map_err(unavailable)?;
    for path in home.ancestors() {
        if number_of(path)? == root_number {
            return enclosing();
        }
    }
    // The ancestors of the home's canonical path are not the only directories
    // that hold it: a volume can be mounted at a second path. Probe for the
    // home itself beneath the root, at every trailing part of its own path.
    // A link to the home placed there is refused as well.
    let home_number = number_of(&home)?;
    let names: Vec<_> = home
        .components()
        .filter_map(|part| match part {
            std::path::Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    for start in 0..names.len() {
        let beneath = names[start..]
            .iter()
            .fold(root.to_owned(), |path, name| path.join(name));
        if is_directory(&beneath, &home_number) {
            return enclosing();
        }
    }
    // macOS mounts the data volume, which holds every home, at this path as
    // well as through `/`. Its ancestors hold the home too.
    #[cfg(target_os = "macos")]
    {
        let alias = home
            .strip_prefix("/")
            .map(|relative| Path::new("/System/Volumes/Data").join(relative))
            .map_err(|_| ProjectError::Invalid("the protected home directory is not absolute"))?;
        if is_directory(&alias, &home_number) {
            for path in alias.ancestors() {
                if number_of(path)? == root_number {
                    return enclosing();
                }
            }
        }
    }
    Ok(())
}

/// Whether `path` is the directory with this file number. A path that does
/// not exist or cannot be read is not that directory.
fn is_directory(path: &Path, number: &[u8]) -> bool {
    fs::metadata(path)
        .ok()
        .filter(fs::Metadata::is_dir)
        .and_then(|metadata| directory_number(path, &metadata).ok())
        .is_some_and(|found| found == number)
}

fn guard_directory_ancestors(root: &Path, protected: Vec<PathBuf>) -> Result<()> {
    let unavailable =
        |_| ProjectError::Invalid("protected Project-root boundaries could not be verified");
    let mut excluded = Vec::new();
    for path in protected {
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {
                // The protected name itself can be an owner-configured link.
                excluded.push(directory_number(&path, &metadata)?);
            }
            Ok(_) => (),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.kind() == io::ErrorKind::NotADirectory => {}
            Err(error) => return Err(unavailable(error)),
        }
    }
    for ancestor in root.ancestors() {
        let metadata = fs::metadata(ancestor).map_err(unavailable)?;
        if excluded.contains(&directory_number(ancestor, &metadata)?) {
            return Err(ProjectError::Invalid(
                "Project root is inside protected owner or daemon state",
            ));
        }
    }
    Ok(())
}

pub(super) fn fingerprint(directory: &File) -> Result<Vec<u8>> {
    let metadata = directory
        .metadata()
        .map_err(|_| ProjectError::Invalid("Project directory metadata is unavailable"))?;
    if !metadata.is_dir() {
        return Err(ProjectError::Invalid("Project root is not a directory"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(ProjectError::Invalid(
                "Project root changed to a directory reparse point",
            ));
        }
    }
    let mut identity = file_number(directory)?;
    // A deleted directory's file number may be recycled while the daemon is
    // offline. Require a creation timestamp as well; ctime changes on ordinary
    // edits and mtime would authorize a copied directory with preserved times.
    let birth = metadata
        .created()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .filter(|birth| !birth.is_zero())
        .ok_or(ProjectError::Invalid(
            "filesystem does not expose a persistent Project directory creation time",
        ))?;
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        identity.extend_from_slice(&metadata.st_gen().to_be_bytes());
    }
    identity.extend_from_slice(&birth.as_secs().to_be_bytes());
    identity.extend_from_slice(&birth.subsec_nanos().to_be_bytes());
    Ok(identity)
}

#[cfg(unix)]
fn open_directory(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(unix)]
fn file_number(file: &File) -> Result<Vec<u8>> {
    let metadata = file
        .metadata()
        .map_err(|_| ProjectError::Invalid("Project directory identity unavailable"))?;
    unix_file_number(&metadata)
}

// Looking up an ancestor only needs traversal permission, never a directory listing.
#[cfg(unix)]
fn directory_number(_path: &Path, metadata: &fs::Metadata) -> Result<Vec<u8>> {
    unix_file_number(metadata)
}

#[cfg(unix)]
fn unix_file_number(metadata: &fs::Metadata) -> Result<Vec<u8>> {
    use std::os::unix::fs::MetadataExt;
    if metadata.ino() == 0 {
        return Err(ProjectError::Invalid(
            "filesystem returned an unusable inode",
        ));
    }
    let mut identity = vec![1];
    identity.extend_from_slice(&metadata.dev().to_be_bytes());
    identity.extend_from_slice(&metadata.ino().to_be_bytes());
    Ok(identity)
}

#[cfg(windows)]
fn open_directory(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };
    fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(windows)]
fn file_number(file: &File) -> Result<Vec<u8>> {
    let (volume, file_id) =
        crate::ward::windows_file_identity_from_open_file(file).map_err(|_| {
            ProjectError::Invalid("filesystem does not expose a persistent Project directory ID")
        })?;
    let mut identity = vec![2];
    identity.extend_from_slice(&volume.to_be_bytes());
    identity.extend_from_slice(&file_id);
    Ok(identity)
}

#[cfg(windows)]
fn directory_number(path: &Path, _metadata: &fs::Metadata) -> Result<Vec<u8>> {
    let resolved = path
        .canonicalize()
        .map_err(|_| ProjectError::Invalid("protected directory cannot be resolved"))?;
    let file = open_directory(&resolved)
        .map_err(|_| ProjectError::Invalid("protected directory identity unavailable"))?;
    file_number(&file)
}
