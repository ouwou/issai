//! Replaces methods of an object's class and functions that a module imports, and puts them back.

use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use windows_sys::Win32::System::Memory::*;

/// One method, replaced for every object of the same class.
#[derive(Default)]
pub struct Patch {
    slot: AtomicUsize,
    original: AtomicUsize,
}

impl Patch {
    pub const fn new() -> Self {
        Self { slot: AtomicUsize::new(0), original: AtomicUsize::new(0) }
    }

    /// What was there before. The caller turns it into its real type. Never called before `put`.
    pub fn original(&self) -> *const c_void {
        self.original.load(SeqCst) as *const c_void
    }

    /// Replaces a method by its position in the table of an object's class.
    pub unsafe fn put(&self, object: *mut c_void, index: usize, new: *const c_void) -> bool {
        unsafe {
            let slot = (*(object as *const *const usize)).add(index);
            self.put_at(slot as usize, *slot, *slot, new)
        }
    }

    /// Replaces what `module` calls when it calls `function` of another, which it only looks up
    /// when first needed. Nothing happens if it does not call that.
    pub unsafe fn put_import(&self, module: *const u8, function: &CStr, real: usize, new: *const c_void) -> bool {
        unsafe {
            match delayed_import(module, function) {
                // Until it was looked up, there is something else in its place, which must not be
                // used later: it would put itself back.
                Some(slot) if real != 0 => self.put_at(slot as usize, *slot, real, new),
                _ => false,
            }
        }
    }

    unsafe fn put_at(&self, slot: usize, now: usize, original: usize, new: *const c_void) -> bool {
        if self.slot.load(SeqCst) != 0 {
            return true;
        }
        // In this order, because Explorer may call it at once.
        self.original.store(original, SeqCst);
        self.slot.store(slot, SeqCst);
        let done = unsafe { write(slot, now, new as usize) };
        if !done {
            self.slot.store(0, SeqCst);
        }
        done
    }

    /// Whether the original is back. It is not if someone else replaced the method after this did,
    /// and still passes calls on to here.
    pub unsafe fn undo(&self, new: *const c_void) -> bool {
        let slot = self.slot.load(SeqCst);
        if slot == 0 {
            return true;
        }
        let done = unsafe { write(slot, new as usize, self.original.load(SeqCst)) };
        if done {
            self.slot.store(0, SeqCst);
        }
        done
    }
}

/// Only if `old` is what is there.
unsafe fn write(slot: usize, old: usize, new: usize) -> bool {
    unsafe {
        let mut page: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
        VirtualQuery(slot as *const c_void, &mut page, size_of_val(&page));
        // Code next to it may run at this very moment.
        let has_code =
            page.Protect & (PAGE_EXECUTE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY) != 0;
        let open = if has_code { PAGE_EXECUTE_READWRITE } else { PAGE_READWRITE };
        let mut before = 0;
        if VirtualProtect(slot as *const c_void, size_of::<usize>(), open, &mut before) == 0 {
            return false;
        }
        let done = (*(slot as *const AtomicUsize)).compare_exchange(old, new, SeqCst, SeqCst).is_ok();
        VirtualProtect(slot as *const c_void, size_of::<usize>(), before, &mut before);
        done
    }
}

/// Where a loaded module keeps the address of a function that it imports when first needed.
unsafe fn delayed_import(module: *const u8, function: &CStr) -> Option<*const usize> {
    const NEW_HEADER: usize = 0x3C;
    /// From the new header to the entry about such imports, in 64-bit programs.
    const DIRECTORY: usize = 24 + 112 + 13 * 8;
    const ENTRY: usize = 32;
    const ADDRESSES: usize = 12;
    const NAMES: usize = 16;
    const BY_NUMBER: u64 = 1 << 63;
    unsafe {
        let at = |offset: usize| (module.add(offset) as *const u32).read_unaligned() as usize;
        let table = at(at(NEW_HEADER) + DIRECTORY);
        if table == 0 {
            return None;
        }
        for entry in (0..).map(|i| table + i * ENTRY).take_while(|&e| at(e + 4) != 0) {
            let names = module.add(at(entry + NAMES)) as *const u64;
            for i in (0..).take_while(|&i| *names.add(i) != 0) {
                let name = *names.add(i);
                // The name comes after a number of two bytes.
                if name & BY_NUMBER == 0 && CStr::from_ptr(module.add(name as usize + 2).cast()) == function {
                    return Some((module.add(at(entry + ADDRESSES)) as *const usize).add(i));
                }
            }
        }
        None
    }
}
