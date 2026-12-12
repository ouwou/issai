//! Memory set aside for when Windows has none left to give. A program is normally stopped when it
//! asks in vain, and that must not happen to a Task Manager, which is needed most just then.

use std::alloc::{GlobalAlloc, Layout, System};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};

/// Several times what the Task Manager asks for while it shows. Takes no room in memory until it
/// is used, only Windows' word that there will be some.
const SIZE: usize = 8 << 20;

/// What comes before everything handed out, and how far apart things begin.
const HEADER: usize = size_of::<Block>();

#[repr(C, align(16))]
struct Block {
    /// In bytes, with this.
    size: usize,
    /// The next free one, if this is free.
    next: *mut Block,
}

/// The free blocks, in the order of where they are.
struct Reserve(*mut Block);

unsafe impl Send for Reserve {}

static RESERVE: Mutex<Reserve> = Mutex::new(Reserve(null_mut()));
static START: AtomicUsize = AtomicUsize::new(0);

impl Reserve {
    /// `start` must be aligned as a block is.
    unsafe fn new(start: *mut u8, size: usize) -> Self {
        let first = start.cast::<Block>();
        unsafe { first.write(Block { size, next: null_mut() }) };
        Self(first)
    }

    /// The first that is large enough. Null if there is none.
    unsafe fn take(&mut self, bytes: usize) -> *mut u8 {
        let Some(size) = bytes.max(1).checked_next_multiple_of(HEADER).and_then(|b| b.checked_add(HEADER)) else {
            return null_mut();
        };
        unsafe {
            let mut link = &raw mut self.0;
            while !(*link).is_null() {
                let block = *link;
                if (*block).size < size {
                    link = &raw mut (*block).next;
                    continue;
                }
                let left = (*block).size - size;
                if left > HEADER {
                    let rest = block.byte_add(size);
                    rest.write(Block { size: left, next: (*block).next });
                    *link = rest;
                    (*block).size = size;
                } else {
                    *link = (*block).next;
                }
                return block.cast::<u8>().add(HEADER);
            }
            null_mut()
        }
    }

    /// Takes back what it handed out, and joins it with what is free around it.
    unsafe fn give(&mut self, p: *mut u8) {
        unsafe {
            let block = p.sub(HEADER).cast::<Block>();
            let mut before: *mut Block = null_mut();
            let mut after = self.0;
            while !after.is_null() && after < block {
                (before, after) = (after, (*after).next);
            }
            let touches = |a: *mut Block, b: *mut Block| !b.is_null() && a.byte_add((*a).size) == b;
            (*block).next = after;
            if touches(block, after) {
                ((*block).size, (*block).next) = ((*block).size + (*after).size, (*after).next);
            }
            if before.is_null() {
                self.0 = block;
            } else if touches(before, block) {
                ((*before).size, (*before).next) = ((*before).size + (*block).size, (*block).next);
            } else {
                (*before).next = block;
            }
        }
    }
}

/// Sets the memory aside, while there is some.
pub fn prepare() {
    let mut reserve = RESERVE.lock().unwrap();
    if START.load(Relaxed) != 0 {
        return;
    }
    unsafe {
        let start = VirtualAlloc(null(), SIZE, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        if !start.is_null() {
            *reserve = Reserve::new(start.cast(), SIZE);
            START.store(start as usize, Relaxed);
        }
    }
}

fn is_from_here(p: *mut u8) -> bool {
    let start = START.load(Relaxed);
    start != 0 && (start..start + SIZE).contains(&(p as usize))
}

/// The usual memory, and the reserve once there is no more of that.
pub struct Allocator;

impl Allocator {
    unsafe fn spare(&self, layout: Layout) -> *mut u8 {
        if layout.align() > HEADER {
            return null_mut();
        }
        unsafe { RESERVE.lock().unwrap().take(layout.size()) }
    }
}

unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe {
            let p = System.alloc(layout);
            if p.is_null() { self.spare(layout) } else { p }
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe {
            let p = System.alloc_zeroed(layout);
            if !p.is_null() {
                return p;
            }
            let p = self.spare(layout);
            if !p.is_null() {
                p.write_bytes(0, layout.size());
            }
            p
        }
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe {
            if is_from_here(p) {
                RESERVE.lock().unwrap().give(p);
            } else {
                System.dealloc(p, layout);
            }
        }
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        unsafe {
            if !is_from_here(p) {
                let new = System.realloc(p, layout, size);
                if !new.is_null() {
                    return new;
                }
            }
            let new = self.alloc(Layout::from_size_align_unchecked(size, layout.align()));
            if !new.is_null() {
                new.copy_from_nonoverlapping(p, layout.size().min(size));
                self.dealloc(p, layout);
            }
            new
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hands_out_and_takes_back() {
        const ALL: usize = 64 << 10;
        let mut memory = vec![0u128; ALL / 16];
        let start = memory.as_mut_ptr().cast::<u8>();
        unsafe {
            let mut reserve = Reserve::new(start, ALL);
            assert!(reserve.take(ALL).is_null() && reserve.take(usize::MAX).is_null());
            let whole = reserve.take(ALL - HEADER);
            assert!(!whole.is_null() && reserve.0.is_null() && reserve.take(1).is_null());
            reserve.give(whole);

            // Whatever order things come and go in, nothing overlaps and nothing is lost.
            let mut held: Vec<(*mut u8, usize, u8)> = Vec::new();
            let mut random = 12345u32;
            for i in 0..20_000u32 {
                random = random.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let n = (random >> 16) as usize;
                if n.is_multiple_of(2) {
                    let size = n % 3000;
                    let p = reserve.take(size);
                    if !p.is_null() {
                        assert_eq!(p as usize % 16, 0);
                        p.write_bytes(i as u8, size);
                        held.push((p, size, i as u8));
                    }
                } else if !held.is_empty() {
                    let (p, size, mark) = held.swap_remove(n % held.len());
                    assert!(std::slice::from_raw_parts(p, size).iter().all(|&b| b == mark));
                    reserve.give(p);
                }
            }
            for (p, ..) in held {
                reserve.give(p);
            }
            assert!(reserve.0.cast::<u8>() == start && (*reserve.0).size == ALL && (*reserve.0).next.is_null());
        }
    }

    #[test]
    fn steps_in() {
        prepare();
        prepare();
        let layout = Layout::array::<u64>(100).unwrap();
        unsafe {
            // As if the usual memory was gone.
            let p = Allocator.spare(layout);
            assert!(is_from_here(p));
            p.write_bytes(7, layout.size());
            let p = Allocator.realloc(p, layout, 4000);
            assert!(!is_from_here(p) && std::slice::from_raw_parts(p, 800).iter().all(|&b| b == 7));
            Allocator.dealloc(p, Layout::from_size_align(4000, 8).unwrap());
            assert!(Allocator.spare(Layout::from_size_align(8, 64).unwrap()).is_null());
            assert_eq!((*RESERVE.lock().unwrap().0).size, SIZE);
        }
    }
}
