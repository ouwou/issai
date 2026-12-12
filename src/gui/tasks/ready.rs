//! Keeps the window in memory. When there is too little of that, Windows puts what was not used
//! for a while on a disk, which by then is so busy that getting it back takes very long.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::ProcessStatus::QueryWorkingSet;
use windows_sys::Win32::System::Threading::*;

use crate::gui::wide;

const PAGE: usize = 4096;
/// More than the window needs. If there is more, it is for something else.
const MOST: usize = 64 << 20;
/// For everything else in this program.
const ROOM: usize = 16 << 20;

/// Lets go of everything in memory, so that what is there afterwards is what was needed since.
pub fn let_go() {
    unsafe { SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX) };
}

/// Keeps everything in memory that is there now, and all of this program. Returns how many bytes
/// that are, 0 if it was not possible.
pub fn keep() -> usize {
    let mut ranges = in_memory();
    ranges.extend(program());
    let total: usize = ranges.iter().map(|r| r.1).sum();
    if total == 0 || total > MOST || !make_room(total + ROOM) {
        return 0;
    }
    let mut kept = 0;
    for (start, size) in ranges {
        if unsafe { VirtualLock(start as *const _, size) } != 0 {
            kept += size;
            continue;
        }
        // One page that cannot stay does not keep others from it.
        let pages = (start..start + size).step_by(PAGE);
        kept += pages.filter(|&p| unsafe { VirtualLock(p as *const _, PAGE) } != 0).count() * PAGE;
    }
    kept
}

/// Where the pages are that are in memory, as starts and sizes.
fn in_memory() -> Vec<(usize, usize)> {
    let mut list = vec![0usize; 16 << 10];
    for _ in 0..5 {
        let size = size_of_val(&list[..]) as u32;
        if unsafe { QueryWorkingSet(GetCurrentProcess(), list.as_mut_ptr().cast(), size) } != 0 {
            let count = list[0];
            // The lowest bits say more about each page.
            let mut pages: Vec<usize> = list[1..].iter().take(count).map(|p| p & !(PAGE - 1)).collect();
            pages.sort_unstable();
            return joined(&pages);
        }
        if unsafe { GetLastError() } != ERROR_BAD_LENGTH {
            break;
        }
        // More may come meanwhile.
        let needed = list[0] + 4096;
        list.resize(needed, 0);
    }
    Vec::new()
}

fn joined(pages: &[usize]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for &page in pages {
        match out.last_mut() {
            Some((start, size)) if *start + *size == page => *size += PAGE,
            _ => out.push((page, PAGE)),
        }
    }
    out
}

/// This program itself, which is small: also what it only does once something is ended.
fn program() -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let base = unsafe { GetModuleHandleW(null()) } as usize;
    let mut at = base;
    loop {
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let size = size_of_val(&info);
        if unsafe { VirtualQuery(at as *const _, &mut info, size) } == 0 || info.AllocationBase as usize != base {
            return out;
        }
        if info.State == MEM_COMMIT && info.Protect & (PAGE_NOACCESS | PAGE_GUARD) == 0 {
            out.push((at, info.RegionSize));
        }
        at += info.RegionSize;
    }
}

/// Only as much can be kept as this program may have at least.
fn make_room(size: usize) -> bool {
    unsafe {
        // Every user has this right, but programs have to ask for it.
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token) != 0 {
            let mut to: TOKEN_PRIVILEGES = std::mem::zeroed();
            to.PrivilegeCount = 1;
            to.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
            let name = wide("SeIncreaseWorkingSetPrivilege");
            if LookupPrivilegeValueW(null(), name.as_ptr(), &mut to.Privileges[0].Luid) != 0 {
                AdjustTokenPrivileges(token, 0, &to, 0, null_mut(), null_mut());
            }
            CloseHandle(token);
        }
        let limits = QUOTA_LIMITS_HARDWS_MIN_DISABLE | QUOTA_LIMITS_HARDWS_MAX_DISABLE;
        SetProcessWorkingSetSizeEx(GetCurrentProcess(), size, size + MOST, limits) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_is_in_memory() {
        assert_eq!(joined(&[PAGE, 2 * PAGE, 5 * PAGE]), [(PAGE, 2 * PAGE), (5 * PAGE, PAGE)]);
        assert!(joined(&[]).is_empty());
        let data = vec![7u8; 3 * PAGE];
        let holds = |ranges: &[(usize, usize)], p: usize| ranges.iter().any(|&(s, n)| (s..s + n).contains(&p));
        assert!(holds(&in_memory(), data.as_ptr() as usize + PAGE));
        assert!(holds(&program(), finds_what_is_in_memory as *const () as usize));
    }
}
