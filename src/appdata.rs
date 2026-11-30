//! The folder for saved indexes. They list every user's filenames, so only administrators and
//! the system may read them.

use std::fs;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_SUCCESS, LocalFree};
use windows_sys::Win32::Security::Authorization::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, SetFileAttributesW,
};
use windows_sys::Win32::UI::Shell::FOLDERID_ProgramData;

use crate::admin::known_folder;

/// Owned by Administrators, no inheritance, full access for System and Administrators only.
const ACCESS: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// Creates `%ProgramData%\issai`, or a folder inside it.
pub fn secure_dir(sub: &str) -> io::Result<PathBuf> {
    let root = known_folder(&FOLDERID_ProgramData)?.join("issai");
    create(&root)?;
    if sub.is_empty() {
        return Ok(root);
    }
    let dir = root.join(sub);
    create(&dir)?;
    Ok(dir)
}

/// The folder for a drive's index on that drive.
pub fn drive_dir(letter: char) -> io::Result<PathBuf> {
    let dir = drive_path(letter);
    create(&dir)?;
    // Out of the way, like other system folders at the top of a drive. Purely cosmetic.
    unsafe { SetFileAttributesW(wide(&dir).as_ptr(), FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) };
    Ok(dir)
}

/// Deletes a drive's index folder, if there is one and it is ours. Returns whether there was.
pub fn remove_drive_dir(letter: char) -> io::Result<bool> {
    let dir = drive_path(letter);
    if !dir.exists() {
        return Ok(false);
    }
    check_owner(&dir, &wide(&dir))?;
    fs::remove_dir_all(&dir).map(|_| true)
}

fn drive_path(letter: char) -> PathBuf {
    PathBuf::from(format!(r"{letter}:\$issai"))
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn create(dir: &Path) -> io::Result<()> {
    let path = wide(dir);
    let access: Vec<u16> = ACCESS.encode_utf16().chain([0]).collect();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    let created = unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            access.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let ok = CreateDirectoryW(path.as_ptr(), &attributes);
        let error = io::Error::last_os_error();
        LocalFree(descriptor);
        if ok != 0 { Ok(()) } else { Err(error) }
    };
    match created {
        Err(e) if e.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) => check_owner(dir, &path),
        other => other,
    }
}

/// Anyone may create folders in ProgramData, so do not trust one that somebody else made.
fn check_owner(dir: &Path, path: &[u16]) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    let plain = meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0;
    let mut owner: PSID = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    let trusted = unsafe {
        let status = GetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        );
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let trusted =
            [WinBuiltinAdministratorsSid, WinLocalSystemSid].iter().any(|&kind| IsWellKnownSid(owner, kind) != 0);
        LocalFree(descriptor);
        trusted
    };
    if plain && trusted {
        return Ok(());
    }
    Err(io::Error::other(format!("{} was not created by an administrator; delete it first", dir.display())))
}
