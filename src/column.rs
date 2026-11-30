//! Arrays that are either growable in place or views into a read-only mapped file.
//!
//! Growable columns reserve address space up front and commit it as needed, so growing never
//! copies and never holds two versions of the data.

use std::ffi::c_void;
use std::ops::{Deref, DerefMut};
use std::ptr::null;
use std::sync::Arc;

use windows_sys::Win32::System::Memory::*;

use crate::mapped::MappedFile;

/// Address space only; costs nothing until committed. Fits 2^32 four-byte items.
const RESERVE: usize = 1 << 34;
const MIN_COMMIT: usize = 1 << 16;

/// Types that are valid for any bit pattern and have no padding.
pub trait Plain: Copy + Send + Sync + 'static {}
impl Plain for u8 {}
impl Plain for u32 {}
impl Plain for u64 {}

enum Storage {
    Owned {
        committed: usize,
    },
    /// Keeps the mapping alive.
    Mapped {
        _file: Arc<MappedFile>,
    },
}

pub struct Column<T: Plain> {
    ptr: *mut T,
    len: usize,
    storage: Storage,
}

unsafe impl<T: Plain> Send for Column<T> {}
unsafe impl<T: Plain> Sync for Column<T> {}

impl<T: Plain> Default for Column<T> {
    fn default() -> Self {
        let ptr = unsafe { VirtualAlloc(null(), RESERVE, MEM_RESERVE, PAGE_NOACCESS) };
        assert!(!ptr.is_null(), "out of address space");
        Self { ptr: ptr as *mut T, len: 0, storage: Storage::Owned { committed: 0 } }
    }
}

impl<T: Plain> Column<T> {
    pub fn copied(values: &[T]) -> Self {
        let mut c = Self::default();
        c.extend_from_slice(values);
        c
    }

    /// A view of part of a mapped file; `None` if it is misaligned or out of bounds.
    pub fn mapped(file: &Arc<MappedFile>, offset: usize, bytes: usize) -> Option<Self> {
        let part = file.bytes().get(offset..offset.checked_add(bytes)?)?;
        let ptr = part.as_ptr() as *mut T;
        (ptr.is_aligned() && bytes.is_multiple_of(size_of::<T>())).then(|| Self {
            ptr,
            len: bytes / size_of::<T>(),
            storage: Storage::Mapped { _file: file.clone() },
        })
    }

    fn ensure(&mut self, extra: usize) {
        let Storage::Owned { committed } = &mut self.storage else { panic!("mapped columns are read-only") };
        let need = (self.len + extra) * size_of::<T>();
        if need <= *committed {
            return;
        }
        // Growing by a fraction keeps the number of calls low without much slack.
        let grow = (need - *committed).max(*committed / 32).next_multiple_of(MIN_COMMIT);
        assert!(*committed + grow <= RESERVE, "column is full");
        let at = unsafe { (self.ptr as *mut u8).add(*committed) };
        let ok = unsafe { VirtualAlloc(at as *const c_void, grow, MEM_COMMIT, PAGE_READWRITE) };
        assert!(!ok.is_null(), "out of memory");
        *committed += grow;
    }

    pub fn push(&mut self, value: T) {
        self.ensure(1);
        unsafe { self.ptr.add(self.len).write(value) };
        self.len += 1;
    }

    pub fn extend_from_slice(&mut self, values: &[T]) {
        self.ensure(values.len());
        unsafe { std::ptr::copy_nonoverlapping(values.as_ptr(), self.ptr.add(self.len), values.len()) };
        self.len += values.len();
    }

    pub fn bytes(&self) -> usize {
        self.len * size_of::<T>()
    }

    pub fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.bytes()) }
    }
}

impl<T: Plain> Deref for Column<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl<T: Plain> DerefMut for Column<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        assert!(matches!(self.storage, Storage::Owned { .. }), "mapped columns are read-only");
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl<T: Plain> Drop for Column<T> {
    fn drop(&mut self) {
        if matches!(self.storage, Storage::Owned { .. }) {
            unsafe { VirtualFree(self.ptr as *mut c_void, 0, MEM_RELEASE) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_in_place() {
        let mut c = Column::<u32>::default();
        for i in 0..600_000 {
            c.push(i);
        }
        c.extend_from_slice(&vec![7; 1_000_000]);
        assert_eq!(c.len(), 1_600_000);
        assert!(c[..600_000].iter().enumerate().all(|(i, &v)| i as u32 == v));
        assert!(c[600_000..].iter().all(|&v| v == 7));
    }
}
