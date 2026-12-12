//! The CEF reference-counted object a Rust handler lives inside.

use cef::rc::{Rc, RcImpl};
use cef::sys::cef_base_ref_counted_t;

/// The CEF object, of C struct type `S`, that embeds the handler `I`. It is
/// null from the handler's construction until CEF's `Wrap*::wrap_rc` hands
/// it the object it was placed in.
pub(crate) struct CefObject<S, I>(*mut RcImpl<S, I>);

impl<S, I> CefObject<S, I> {
    /// CEF's base reference count, the first field of every CEF C struct.
    pub(crate) fn as_base(&self) -> &cef_base_ref_counted_t {
        // SAFETY: `wrap_rc` set the pointer to the live `RcImpl` that owns
        // this handler, and `S` is a `#[repr(C)]` CEF struct whose first
        // field is its `cef_base_ref_counted_t`.
        unsafe { &*(&raw const (*self.0).cef_object).cast::<cef_base_ref_counted_t>() }
    }

    pub(crate) fn raw(&self) -> *mut S {
        self.0.cast()
    }
}

impl<S, I> Default for CefObject<S, I> {
    fn default() -> Self {
        Self(std::ptr::null_mut())
    }
}

impl<S, I> From<*mut RcImpl<S, I>> for CefObject<S, I> {
    fn from(object: *mut RcImpl<S, I>) -> Self {
        Self(object)
    }
}

impl<S, I> Clone for CefObject<S, I> {
    fn clone(&self) -> Self {
        // SAFETY: the clone is a new owner of the CEF object, so it takes a
        // reference that CEF's release of the clone gives back.
        unsafe { self.as_base().add_ref() };
        Self(self.0)
    }
}
