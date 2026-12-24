//! Owner-only Windows security for archival memory paths.
//!
//! Folders `coven-memory` creates, and folders inside a Coven home, get the
//! same protected DACL that `coven-cli` puts on the Coven home in
//! `ensure_private_coven_home`: only the owner has access and nothing is
//! inherited from the parent. Any other folder that already exists is never
//! rewritten: a folder DACL is passed down to everything inside it, so
//! rewriting a user's own folder (their profile, a shared folder) would lock
//! other accounts and system services out of the whole tree. Such a folder is
//! used only if it is already private, and refused otherwise.
//! `coven-memory` does not depend on `coven-cli`, so the calls it needs live
//! here.

use anyhow::{bail, Context, Result};
use std::{ffi::OsStr, io, mem::size_of, os::windows::ffi::OsStrExt, path::Path, ptr};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER,
        HANDLE,
    },
    Security::{
        AclSizeInformation,
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
            SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
        },
        EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorDacl, GetTokenInformation,
        IsWellKnownSid, TokenOwner, TokenUser, WinBuiltinAdministratorsSid,
        WinCreatorOwnerRightsSid, WinCreatorOwnerSid, WinLocalSystemSid, ACCESS_ALLOWED_ACE,
        ACE_HEADER, ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        PSID, SECURITY_ATTRIBUTES, TOKEN_INFORMATION_CLASS, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER,
    },
    Storage::FileSystem::{
        CreateDirectoryW, GetVolumeInformationW, GetVolumePathNameW, FILE_READ_ATTRIBUTES,
        FILE_TRAVERSE, READ_CONTROL, SYNCHRONIZE,
    },
    System::{
        SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE, FILE_PERSISTENT_ACLS},
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

/// Folders: owner-only, passed on to every file and folder created inside.
pub(super) const OWNER_ONLY_DIRECTORY_SDDL: &str = "D:P(A;OICI;GA;;;OW)";
/// Files: owner-only.
pub(super) const OWNER_ONLY_FILE_SDDL: &str = "D:P(A;;GA;;;OW)";

/// Replace the DACL of `path` with the protected one in `sddl`. The owner is
/// left alone: callers check it with [`check_trusted_owner`] first, and the
/// owner can always rewrite the DACL, so this never needs `WRITE_OWNER`. For a
/// folder, Windows also re-applies the new inheritable entry to everything
/// already inside it.
pub(super) fn set_owner_only(path: &Path, sddl: &str) -> Result<()> {
    let descriptor = Descriptor::from_sddl(sddl)?;
    let dacl = descriptor.dacl()?;
    let wide_path = wide(path.as_os_str());
    // SAFETY: every pointer is valid for the duration of the call.
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null_mut(),
        )
    };
    if status != 0 {
        bail!(
            "setting private permissions on {}: Windows error {status}",
            path.display()
        );
    }
    Ok(())
}

/// Create one folder that is owner-only from the moment it exists, so nothing
/// written into it ever inherits the parent's access. Returns `false` if the
/// folder already existed.
pub(super) fn create_private_dir(path: &Path) -> Result<bool> {
    let descriptor = Descriptor::from_sddl(OWNER_ONLY_DIRECTORY_SDDL)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0 .0,
        bInheritHandle: 0,
    };
    let wide_path = wide(path.as_os_str());
    // SAFETY: `wide_path` is NUL-terminated and `attributes` points to a valid
    // descriptor that outlives the call.
    if unsafe { CreateDirectoryW(wide_path.as_ptr(), &attributes) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
            return Ok(false);
        }
        return Err(error)
            .with_context(|| format!("creating private memory directory {}", path.display()));
    }
    Ok(true)
}

/// Refuse `path` unless it is owned by the current user, the token's default
/// owner (the Administrators group for an elevated administrator), SYSTEM or
/// Administrators. Like the Unix uid check, a path someone else owns is never
/// taken over.
pub(super) fn check_trusted_owner(path: &Path) -> Result<()> {
    let security = NamedSecurity::read(path, OWNER_SECURITY_INFORMATION)?;
    let user = CurrentUser::query()?;
    if security.owner.is_null() || !user.trusts(security.owner) {
        bail!(
            "refusing to use {}: it is owned by another account, not the current user",
            shown(path)
        );
    }
    Ok(())
}

/// Refuse a folder whose DACL gives access to anyone outside
/// [`CurrentUser::trusts`]. Its DACL is only read, never changed.
pub(super) fn ensure_dir_is_private(dir: &Path) -> Result<()> {
    let security = NamedSecurity::read(dir, DACL_SECURITY_INFORMATION)?;
    let user = CurrentUser::query()?;
    // SAFETY: `security.dacl` is null or points into the descriptor that
    // `security` keeps alive.
    if !unsafe { dacl_is_private(security.dacl, &user) }? {
        bail!(
            "refusing to use memory directory {}: other accounts can access it. Use a folder \
             that does not exist yet (coven-memory creates it owner-only), or restrict this \
             folder to your account",
            shown(dir)
        );
    }
    Ok(())
}

/// Refuse a volume that cannot store ACLs (FAT32, exFAT): nothing there can
/// be made private.
pub(super) fn ensure_volume_supports_acls(path: &Path) -> Result<()> {
    let wide_path = wide(path.as_os_str());
    let mut root = vec![0u16; wide_path.len().max(261)];
    let mut flags = 0;
    // SAFETY: `wide_path` is NUL-terminated and `root` is at least as long as
    // it, which is enough for its volume mount point.
    let found = unsafe {
        GetVolumePathNameW(wide_path.as_ptr(), root.as_mut_ptr(), root.len() as u32) != 0
            && GetVolumeInformationW(
                root.as_ptr(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut flags,
                ptr::null_mut(),
                0,
            ) != 0
    };
    if !found {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("reading the volume of {}", path.display()));
    }
    if flags & FILE_PERSISTENT_ACLS == 0 {
        bail!(
            "refusing to use {}: its volume does not support file permissions (for example \
             FAT32 or exFAT), so the memory store cannot be made private",
            path.display()
        );
    }
    Ok(())
}

/// Rights that let an account pass through a folder without listing or
/// reading anything in it. Windows 11 profiles grant these to AppContainer
/// capability SIDs (`icacls` shows `(S,X)`).
const TRAVERSE_ONLY: u32 = SYNCHRONIZE | READ_CONTROL | FILE_TRAVERSE | FILE_READ_ATTRIBUTES;

/// Whether every entry that allows access names a trusted account, or only
/// lets someone traverse this folder without passing anything down to files.
/// A null DACL allows everyone. Deny entries only take access away. Any other
/// entry type (callback or object entries) is treated as untrusted.
///
/// # Safety
/// `dacl` must be null or point to a valid ACL.
unsafe fn dacl_is_private(dacl: *const ACL, user: &CurrentUser) -> Result<bool> {
    if dacl.is_null() {
        return Ok(false);
    }
    let mut size = ACL_SIZE_INFORMATION {
        AceCount: 0,
        AclBytesInUse: 0,
        AclBytesFree: 0,
    };
    // SAFETY: `dacl` is valid and `size` is the struct this class asks for.
    if unsafe {
        GetAclInformation(
            dacl,
            (&mut size as *mut ACL_SIZE_INFORMATION).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("reading a memory folder's DACL");
    }
    for index in 0..size.AceCount {
        let mut ace = ptr::null_mut();
        // SAFETY: `index` is below the entry count Windows reported.
        if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
            return Err(io::Error::last_os_error()).context("reading a memory folder's DACL");
        }
        // SAFETY: every entry starts with an ACE_HEADER.
        let (kind, flags) = unsafe {
            let header = &*ace.cast::<ACE_HEADER>();
            (u32::from(header.AceType), u32::from(header.AceFlags))
        };
        if kind == ACCESS_DENIED_ACE_TYPE {
            continue;
        }
        if kind != ACCESS_ALLOWED_ACE_TYPE {
            return Ok(false);
        }
        let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
        // SAFETY: this is an allow entry, which starts with ACCESS_ALLOWED_ACE.
        let mask = unsafe { (*allowed).Mask };
        if mask & !TRAVERSE_ONLY == 0 && flags & OBJECT_INHERIT_ACE == 0 {
            continue;
        }
        // SAFETY: an allow entry's SID starts at `SidStart` and fits in the entry.
        let sid: PSID = unsafe { ptr::addr_of_mut!((*allowed).SidStart) }.cast();
        // OWNER RIGHTS and CREATOR OWNER resolve to the owner, which callers
        // check separately (the folder's) or which is the current user (a
        // file the current user creates).
        let owner_alias = unsafe {
            IsWellKnownSid(sid, WinCreatorOwnerRightsSid) != 0
                || IsWellKnownSid(sid, WinCreatorOwnerSid) != 0
        };
        if !owner_alias && !user.trusts(sid) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `path` for an error message, without the `\\?\` prefix that
/// `canonicalize` adds to a drive path.
fn shown(path: &Path) -> String {
    let text = path.display().to_string();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with(r"UNC\") => rest.to_owned(),
        _ => text,
    }
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

/// A self-relative security descriptor built from SDDL.
struct Descriptor(LocalAllocation);

impl Descriptor {
    fn from_sddl(sddl: &str) -> Result<Self> {
        let sddl = wide(OsStr::new(sddl));
        let mut descriptor = ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; on success `descriptor` is a
        // LocalAlloc'd buffer that `LocalAllocation` frees.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error())
                .context("building an owner-only Windows security descriptor");
        }
        Ok(Self(LocalAllocation(descriptor)))
    }

    /// The DACL, valid while `self` is alive.
    fn dacl(&self) -> Result<*mut ACL> {
        let mut present = 0;
        let mut dacl = ptr::null_mut();
        let mut defaulted = 0;
        // SAFETY: `self.0` is a valid descriptor.
        if unsafe { GetSecurityDescriptorDacl(self.0 .0, &mut present, &mut dacl, &mut defaulted) }
            == 0
            || present == 0
            || dacl.is_null()
        {
            bail!("owner-only Windows security descriptor did not contain a DACL");
        }
        Ok(dacl)
    }
}

/// The owner and DACL Windows has stored for a path. Both pointers point into
/// `_descriptor` and are valid while it is alive.
struct NamedSecurity {
    owner: PSID,
    dacl: *mut ACL,
    _descriptor: LocalAllocation,
}

impl NamedSecurity {
    fn read(path: &Path, information: u32) -> Result<Self> {
        let wide_path = wide(path.as_os_str());
        let mut owner = ptr::null_mut();
        let mut dacl = ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let want_owner = information & OWNER_SECURITY_INFORMATION != 0;
        let want_dacl = information & DACL_SECURITY_INFORMATION != 0;
        // SAFETY: `wide_path` is NUL-terminated; the out pointers are only
        // passed for the parts requested.
        let status = unsafe {
            GetNamedSecurityInfoW(
                wide_path.as_ptr(),
                SE_FILE_OBJECT,
                information,
                if want_owner {
                    &mut owner
                } else {
                    ptr::null_mut()
                },
                ptr::null_mut(),
                if want_dacl {
                    &mut dacl
                } else {
                    ptr::null_mut()
                },
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            bail!(
                "reading the permissions of {}: Windows error {status}",
                path.display()
            );
        }
        Ok(Self {
            owner,
            dacl,
            _descriptor: LocalAllocation(descriptor),
        })
    }
}

/// The current process token's user and default owner, each kept in `usize`
/// words so the buffer is aligned for the struct. The SID each struct points
/// to lives in the same buffer.
struct CurrentUser {
    user: Vec<usize>,
    owner: Vec<usize>,
}

const _: () = assert!(std::mem::align_of::<usize>() >= std::mem::align_of::<TOKEN_USER>());
const _: () = assert!(std::mem::align_of::<usize>() >= std::mem::align_of::<TOKEN_OWNER>());

impl CurrentUser {
    fn query() -> Result<Self> {
        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: the pseudo-handle from `GetCurrentProcess` needs no closing;
        // the token handle is closed by `TokenHandle`.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error()).context("opening the current process token");
        }
        let _token = TokenHandle(token);
        let user = Self {
            user: token_information(token, TokenUser, size_of::<TOKEN_USER>())?,
            owner: token_information(token, TokenOwner, size_of::<TOKEN_OWNER>())?,
        };
        if user.sid().is_null() || user.default_owner().is_null() {
            bail!("the current Windows user token had no SID");
        }
        Ok(user)
    }

    fn sid(&self) -> PSID {
        // SAFETY: `token_information` checked the buffer holds a whole
        // `TOKEN_USER`, and the assertion above guarantees its alignment.
        unsafe { (*self.user.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    fn default_owner(&self) -> PSID {
        // SAFETY: as for `sid`, with `TOKEN_OWNER`.
        unsafe { (*self.owner.as_ptr().cast::<TOKEN_OWNER>()).Owner }
    }

    /// The current user, the token's default owner, SYSTEM and
    /// Administrators. Anyone in the last two can already read every file on
    /// the machine, so a private path may still grant them access.
    fn trusts(&self, sid: PSID) -> bool {
        // SAFETY: `sid` is a valid SID and both token SIDs live in `self`.
        unsafe {
            EqualSid(sid, self.sid()) != 0
                || EqualSid(sid, self.default_owner()) != 0
                || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
        }
    }
}

/// One `GetTokenInformation` class in an aligned buffer at least `min_bytes` long.
fn token_information(
    token: HANDLE,
    class: TOKEN_INFORMATION_CLASS,
    min_bytes: usize,
) -> Result<Vec<usize>> {
    let mut bytes = 0;
    // SAFETY: a null buffer of length 0 asks only for the required size.
    let sized = unsafe { GetTokenInformation(token, class, ptr::null_mut(), 0, &mut bytes) };
    if sized != 0 || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || bytes == 0 {
        bail!("sizing the current Windows user token");
    }
    let mut words = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    let capacity = words.len() * size_of::<usize>();
    // SAFETY: `words` holds at least `bytes` bytes.
    if unsafe { GetTokenInformation(token, class, words.as_mut_ptr().cast(), bytes, &mut bytes) }
        == 0
    {
        return Err(io::Error::last_os_error()).context("reading the current Windows user");
    }
    if (bytes as usize) < min_bytes || bytes as usize > capacity {
        bail!("the current Windows user token returned an invalid size");
    }
    Ok(words)
}

struct TokenHandle(HANDLE);

impl Drop for TokenHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful `OpenProcessToken`.
        unsafe { CloseHandle(self.0) };
    }
}

struct LocalAllocation(*mut std::ffi::c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: the pointer came from a Windows API that allocates with
        // LocalAlloc, or is null, which LocalFree ignores.
        unsafe { LocalFree(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ensure_private_parent, set_private_file, validate_existing_private_file};
    use super::*;
    use std::path::PathBuf;
    use windows_sys::Win32::Security::{
        Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW,
        GetSecurityDescriptorOwner,
    };

    fn temp_root(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "coven-memory-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// The DACL Windows actually stored for `path`, in SDDL form.
    fn stored_dacl(path: &Path) -> String {
        let security = NamedSecurity::read(path, DACL_SECURITY_INFORMATION).unwrap();
        let mut text = ptr::null_mut();
        assert_ne!(
            unsafe {
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    security._descriptor.0,
                    SDDL_REVISION_1,
                    DACL_SECURITY_INFORMATION,
                    &mut text,
                    ptr::null_mut(),
                )
            },
            0
        );
        let _text = LocalAllocation(text.cast());
        let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
        String::from_utf16(unsafe { std::slice::from_raw_parts(text, len) }).unwrap()
    }

    /// The entries of a DACL in SDDL form, e.g. `["A;;FA;;;OW"]`.
    fn aces(dacl: &str) -> Vec<&str> {
        dacl.split('(')
            .skip(1)
            .map(|ace| ace.trim_end_matches(')'))
            .collect()
    }

    /// A protected DACL that only allows the owner. Windows may store a
    /// folder's entry as two: one for the folder and one for inheritance.
    fn assert_owner_only(path: &Path) -> String {
        let dacl = stored_dacl(path);
        let flags = dacl
            .strip_prefix("D:")
            .and_then(|rest| rest.split('(').next())
            .unwrap_or_else(|| panic!("{}: unexpected DACL {dacl}", path.display()));
        assert!(
            flags.contains('P'),
            "{}: not protected: {dacl}",
            path.display()
        );
        let entries = aces(&dacl);
        assert!(
            !entries.is_empty()
                && entries
                    .iter()
                    .all(|ace| ace.starts_with("A;") && ace.ends_with(";;;OW")),
            "{}: grants someone other than the owner: {dacl}",
            path.display()
        );
        assert!(
            entries
                .iter()
                .any(|ace| ace.split(';').nth(2) == Some("FA") && !ace.contains("IO")),
            "{}: owner lacks full control: {dacl}",
            path.display()
        );
        dacl
    }

    fn create_junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap()
            .status;
        assert!(
            status.success(),
            "creating test junction {}",
            link.display()
        );
    }

    /// A folder like the root of a second drive: Authenticated Users get
    /// Modify, which has no WRITE_OWNER.
    const MODIFY_FOR_EVERY_USER_SDDL: &str = "D:P(A;OICI;FA;;;OW)(A;OICI;0x1301bf;;;AU)";
    /// A folder like `%USERPROFILE%`: the user, SYSTEM and Administrators.
    const PROFILE_LIKE_SDDL: &str = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

    #[test]
    fn new_folders_outside_the_coven_home_are_owner_only_from_creation() {
        let root = temp_root("acl");
        set_owner_only(&root, MODIFY_FOR_EVERY_USER_SDDL).unwrap();
        let root_before = stored_dacl(&root);
        let memory = root.join("nested").join("memory");
        let db = memory.join("archival.sqlite3");

        ensure_private_parent(&db).unwrap();
        // Files that SQLite and the index create later inherit only the owner.
        std::fs::write(&db, b"").unwrap();
        let wal = memory.join("archival.sqlite3-wal");
        std::fs::write(&wal, b"").unwrap();
        let journal = memory.join("archival.sqlite3-journal");
        std::fs::write(&journal, b"").unwrap();
        set_private_file(&db).unwrap();

        for folder in [root.join("nested"), memory.clone()] {
            let dacl = assert_owner_only(&folder);
            assert!(
                aces(&dacl)
                    .iter()
                    .any(|ace| ace.split(';').nth(1).is_some_and(|f| f.contains("OICI"))),
                "{}: the folder entry must pass to new children: {dacl}",
                folder.display()
            );
        }
        assert_owner_only(&db);
        assert_owner_only(&wal);
        let journal_dacl = stored_dacl(&journal);
        assert_eq!(
            aces(&journal_dacl),
            ["A;ID;FA;;;OW"],
            "a file SQLite creates must inherit only the owner: {journal_dacl}"
        );
        assert_eq!(
            stored_dacl(&root),
            root_before,
            "the folder the user chose to put it under must not change"
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_existing_shared_folder_is_refused_and_left_unchanged() {
        let root = temp_root("shared");
        set_owner_only(&root, MODIFY_FOR_EVERY_USER_SDDL).unwrap();
        let before = stored_dacl(&root);
        let db = root.join("archival.sqlite3");

        let error = ensure_private_parent(&db).unwrap_err().to_string();
        assert!(error.contains("other accounts can access it"), "{error}");
        assert!(
            !error.contains(r"\\?\"),
            "show the path as the user wrote it: {error}"
        );
        assert_eq!(
            stored_dacl(&root),
            before,
            "a refused folder must not change"
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_existing_private_folder_is_used_without_rewriting_it() {
        let root = temp_root("private");
        set_owner_only(&root, PROFILE_LIKE_SDDL).unwrap();
        let before = stored_dacl(&root);
        // A store left by an earlier run, with the access the folder passes down.
        let db = root.join("archival.sqlite3");
        std::fs::write(&db, b"").unwrap();

        ensure_private_parent(&db).unwrap();
        validate_existing_private_file(&db).unwrap();
        set_private_file(&db).unwrap();

        assert_eq!(
            stored_dacl(&root),
            before,
            "the user's folder must not change"
        );
        assert_owner_only(&db);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn folders_inside_a_coven_home_are_hardened_even_when_they_exist() {
        let root = temp_root("coven-home");
        let memory = root.join(".coven").join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        set_owner_only(&root.join(".coven"), MODIFY_FOR_EVERY_USER_SDDL).unwrap();
        let stale_index = memory.join("archival.tvim");
        std::fs::write(&stale_index, b"").unwrap();

        ensure_private_parent(&memory.join("archival.sqlite3")).unwrap();

        assert_owner_only(&root.join(".coven"));
        assert_owner_only(&memory);
        // Changing the folder re-applies its entry to what was already inside,
        // replacing the access it had inherited before.
        let stale = stored_dacl(&stale_index);
        assert_eq!(
            aces(&stale),
            ["A;ID;FA;;;OW"],
            "existing files must keep only the inherited owner entry: {stale}"
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_a_junctioned_coven_home() {
        let root = temp_root("junction");
        let target = temp_root("junction-target");
        create_junction(&root.join(".coven"), &target);
        let db = root.join(".coven/memory/archival.sqlite3");

        let error = ensure_private_parent(&db).unwrap_err().to_string();
        assert!(error.contains("path is a symlink"), "{error}");
        assert!(
            !target.join("memory").exists(),
            "nothing may be created through the junction"
        );

        std::fs::remove_dir(root.join(".coven")).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(target).unwrap();
    }

    #[test]
    fn refuses_a_database_path_that_is_not_a_regular_file() {
        let root = temp_root("not-a-file");
        let db = root.join("archival.sqlite3");
        std::fs::create_dir(&db).unwrap();

        let error = validate_existing_private_file(&db).unwrap_err().to_string();
        assert!(error.contains("path is not a regular file"), "{error}");

        std::fs::remove_dir_all(root).unwrap();
    }

    /// The owner SID of a descriptor built from `sddl`, and the descriptor
    /// that keeps it alive.
    fn owner_of(sddl: &str) -> (PSID, Descriptor) {
        let descriptor = Descriptor::from_sddl(sddl).unwrap();
        let mut owner = ptr::null_mut();
        let mut defaulted = 0;
        assert_ne!(
            unsafe { GetSecurityDescriptorOwner(descriptor.0 .0, &mut owner, &mut defaulted) },
            0
        );
        (owner, descriptor)
    }

    #[test]
    fn only_the_user_system_and_administrators_are_trusted_owners() {
        let user = CurrentUser::query().unwrap();
        for trusted in ["O:SY", "O:BA"] {
            let (owner, _descriptor) = owner_of(trusted);
            assert!(user.trusts(owner), "{trusted} must be trusted");
        }
        assert!(user.trusts(user.sid()));
        for other in ["O:AU", "O:BU", "O:WD", "O:S-1-5-21-1-2-3-1001"] {
            let (owner, _descriptor) = owner_of(other);
            assert!(!user.trusts(owner), "{other} must not be trusted");
        }
    }

    #[test]
    fn a_dacl_is_private_only_when_every_allow_entry_is_trusted() {
        let user = CurrentUser::query().unwrap();
        let private = [
            "D:P(A;OICI;FA;;;OW)",
            PROFILE_LIKE_SDDL,
            "D:(A;OICIIO;FA;;;CO)(A;;FA;;;SY)",
            // Deny entries only take access away.
            "D:(D;;FA;;;WD)(A;;FA;;;OW)",
            // A Windows 11 profile: an AppContainer capability may only traverse it.
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)(A;;0x100020;;;S-1-15-3-65536-1)",
        ];
        for sddl in private {
            let descriptor = Descriptor::from_sddl(sddl).unwrap();
            assert!(
                unsafe { dacl_is_private(descriptor.dacl().unwrap(), &user) }.unwrap(),
                "{sddl} must count as private"
            );
        }
        let shared = [
            MODIFY_FOR_EVERY_USER_SDDL,
            "D:(A;;0x1200a9;;;BU)(A;;FA;;;OW)",
            // An inherit-only entry still reaches every new store file.
            "D:(A;;FA;;;OW)(A;OICIIO;FR;;;WD)",
            // Listing the folder shows what is stored there.
            "D:(A;;FA;;;OW)(A;;0x100021;;;AU)",
            // Traverse rights passed down to files are execute rights on them.
            "D:(A;;FA;;;OW)(A;OI;0x100020;;;AU)",
        ];
        for sddl in shared {
            let descriptor = Descriptor::from_sddl(sddl).unwrap();
            assert!(
                !unsafe { dacl_is_private(descriptor.dacl().unwrap(), &user) }.unwrap(),
                "{sddl} must not count as private"
            );
        }
        // A null DACL allows everyone.
        assert!(!unsafe { dacl_is_private(ptr::null(), &user) }.unwrap());
    }

    #[test]
    fn the_system_volume_supports_acls() {
        ensure_volume_supports_acls(&std::env::temp_dir()).unwrap();
    }
}
