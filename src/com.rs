//! Just enough COM: calling methods by their position in an interface's table.

use std::ffi::c_void;
use std::io;
use std::ptr::null_mut;

use windows_sys::core::{GUID, HRESULT};

const QUERY_INTERFACE: usize = 0;
const RELEASE: usize = 2;

/// A COM object that releases itself.
pub struct Object(pub *mut c_void);

impl Object {
    /// Takes over the reference returned by a call that stores it through a pointer.
    pub fn from_call(call: impl FnOnce(*mut *mut c_void) -> HRESULT) -> io::Result<Self> {
        let mut raw = null_mut();
        check(call(&mut raw))?;
        if raw.is_null() { Err(io::Error::other("no object")) } else { Ok(Self(raw)) }
    }

    /// The caller must turn this into the method's real type.
    pub unsafe fn method(&self, index: usize) -> *const c_void {
        unsafe { *(*(self.0 as *const *const *const c_void)).add(index) }
    }

    pub unsafe fn query(&self, interface: &GUID) -> io::Result<Object> {
        type Query = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
        unsafe {
            let f: Query = std::mem::transmute(self.method(QUERY_INTERFACE));
            Object::from_call(|out| f(self.0, interface, out))
        }
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        type Release = unsafe extern "system" fn(*mut c_void) -> u32;
        unsafe {
            let f: Release = std::mem::transmute(self.method(RELEASE));
            f(self.0);
        }
    }
}

pub fn check(result: HRESULT) -> io::Result<()> {
    if result < 0 { Err(io::Error::other(format!("error {result:#x}"))) } else { Ok(()) }
}
