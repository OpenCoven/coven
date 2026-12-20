//! Owner-only Windows security for archival memory paths.
//!
//! This applies the same protected DACL that `coven-cli` puts on the Coven
//! home in `ensure_private_coven_home`: the current user is the owner, only
//! the owner has access, and nothing is inherited from the parent.
//! `coven-memory` does not depend on `coven-cli`, so the calls it needs live
//! here.

use anyhow::{bail, Context, Result};
use std::{ffi::OsStr, io, mem::size_of, os::windows::ffi::OsStrExt, path::Path, ptr};
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, LocalFree, ERROR_INSUFFICIENT_BUFFER, HANDLE},
    Security::{
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
            SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
        },
        EqualSid, GetSecurityDescriptorDacl, GetTokenInformation, TokenUser,
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        PSID, TOKEN_QUERY, TOKEN_USER,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

/// Folders: owner-only, passed on to every file and folder created inside.
pub(super) const OWNER_ONLY_DIRECTORY_SDDL: &str = "D:P(A;OICI;GA;;;OW)";
/// Files: owner-only.
pub(super) const OWNER_ONLY_FILE_SDDL: &str = "D:P(A;;GA;;;OW)";

/// Replace the DACL of `path` with the protected one in `sddl`, first making
/// the current user its owner if someone else is. For a folder, Windows also re-applies the new
/// inheritable entry to everything already inside it.
pub(super) fn set_owner_only(path: &Path, sddl: &str) -> Result<()> {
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
    let _descriptor = LocalAllocation(descriptor);

    let mut dacl_present = 0;
    let mut dacl = ptr::null_mut();
    let mut dacl_defaulted = 0;
    // SAFETY: `descriptor` is a valid descriptor; `dacl` points into it and
    // lives as long as `_descriptor`.
    if unsafe {
        GetSecurityDescriptorDacl(
            descriptor,
            &mut dacl_present,
            &mut dacl,
            &mut dacl_defaulted,
        )
    } == 0
        || dacl_present == 0
        || dacl.is_null()
    {
        bail!("owner-only Windows security descriptor did not contain a DACL");
    }

    let user = CurrentUser::query()?;
    let wide_path = wide(path.as_os_str());
    // Writing the owner needs WRITE_OWNER even when it is unchanged, and
    // folders outside the profile (e.g. on another drive) often grant only
    // Modify. The owner can always rewrite the DACL, so only ask to take
    // ownership when the current user is not the owner already.
    let mut information = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
    let mut owner = ptr::null_mut();
    if !owned_by(&wide_path, &user)? {
        information |= OWNER_SECURITY_INFORMATION;
        owner = user.sid();
    }
    // SAFETY: every pointer is valid for the duration of the call.
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            information,
            owner,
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

/// Whether the current user already owns the NUL-terminated `wide_path`.
fn owned_by(wide_path: &[u16], user: &CurrentUser) -> Result<bool> {
    let mut owner = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    // SAFETY: `wide_path` is NUL-terminated; `owner` points into
    // `descriptor`, which `LocalAllocation` frees after the comparison.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        bail!("reading the owner of a memory path: Windows error {status}");
    }
    let _descriptor = LocalAllocation(descriptor);
    // SAFETY: both SIDs are valid while their buffers are alive.
    Ok(!owner.is_null() && unsafe { EqualSid(owner, user.sid()) } != 0)
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

/// The current process token's `TOKEN_USER`, kept in `usize` words so the
/// buffer is aligned for it. The SID it points to lives in the same buffer.
struct CurrentUser {
    words: Vec<usize>,
}

const _: () = assert!(std::mem::align_of::<usize>() >= std::mem::align_of::<TOKEN_USER>());

impl CurrentUser {
    fn query() -> Result<Self> {
        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: the pseudo-handle from `GetCurrentProcess` needs no closing;
        // the token handle is closed by `TokenHandle`.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error()).context("opening the current process token");
        }
        let _token = TokenHandle(token);

        let mut bytes = 0;
        // SAFETY: a null buffer of length 0 asks only for the required size.
        let sized =
            unsafe { GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut bytes) };
        if sized != 0 || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || bytes == 0 {
            bail!("sizing the current Windows user token");
        }
        let mut words = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        let capacity = words.len() * size_of::<usize>();
        // SAFETY: `words` holds at least `bytes` bytes.
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                words.as_mut_ptr().cast(),
                bytes,
                &mut bytes,
            )
        } == 0
        {
            return Err(io::Error::last_os_error()).context("reading the current Windows user");
        }
        if (bytes as usize) < size_of::<TOKEN_USER>() || bytes as usize > capacity {
            bail!("the current Windows user token returned an invalid size");
        }
        let user = Self { words };
        if user.sid().is_null() {
            bail!("the current Windows user token had no SID");
        }
        Ok(user)
    }

    fn sid(&self) -> PSID {
        // SAFETY: `query` checked the buffer holds a whole `TOKEN_USER`, and
        // the assertion above guarantees its alignment.
        unsafe { (*self.words.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }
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
        // SAFETY: the pointer came from a Windows API that allocates with LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ensure_private_parent, set_private_file, validate_existing_private_file};
    use super::*;
    use std::path::PathBuf;
    use windows_sys::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;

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
        let wide_path = wide(path.as_os_str());
        let mut descriptor = ptr::null_mut();
        let status = unsafe {
            GetNamedSecurityInfoW(
                wide_path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(status, 0, "reading the DACL of {}", path.display());
        let _descriptor = LocalAllocation(descriptor);
        let mut text = ptr::null_mut();
        assert_ne!(
            unsafe {
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    descriptor,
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

    #[test]
    fn store_outside_the_coven_home_becomes_owner_only() {
        let root = temp_root("acl");
        let memory = root.join("memory");
        let db = memory.join("archival.sqlite3");
        // An index left by an earlier run, created with the parent's inherited access.
        std::fs::create_dir_all(&memory).unwrap();
        let stale_index = memory.join("archival.tvim");
        std::fs::write(&stale_index, b"").unwrap();

        ensure_private_parent(&db).unwrap();
        std::fs::write(&db, b"").unwrap();
        let wal = memory.join("archival.sqlite3-wal");
        std::fs::write(&wal, b"").unwrap();
        set_private_file(&db).unwrap();

        let folder = assert_owner_only(&memory);
        assert!(
            aces(&folder)
                .iter()
                .any(|ace| ace.split(';').nth(1).is_some_and(|f| f.contains("OICI"))),
            "the folder entry must pass to new children: {folder}"
        );
        assert_owner_only(&db);
        assert_owner_only(&wal);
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
    fn store_under_a_modify_only_folder_becomes_owner_only() {
        // Like the root of a second drive: Authenticated Users get Modify,
        // which has no WRITE_OWNER. The owner can still rewrite the DACL.
        let root = temp_root("modify-only");
        set_owner_only(&root, "D:P(A;OICI;0x1301bf;;;AU)").unwrap();
        let db = root.join("memory").join("archival.sqlite3");

        ensure_private_parent(&db).unwrap();
        std::fs::write(&db, b"").unwrap();
        set_private_file(&db).unwrap();

        assert_owner_only(&root.join("memory"));
        assert_owner_only(&db);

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
}
