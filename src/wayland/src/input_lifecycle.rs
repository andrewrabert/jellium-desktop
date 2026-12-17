// lifecycle_init forwards a wl_display* the app already owns to the
// unsafe input thread init; the function exists for callers that don't
// want to mark themselves unsafe just to pass a pointer through.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

//! Lifecycle wrapper around the Wayland input thread.

use std::ffi::c_void;

use crate::input::InputError;

pub fn lifecycle_init(
    rt: &'static crate::runtime::WlRuntime,
    display: *mut c_void,
) -> Result<(), InputError> {
    let thread = crate::input::init(rt, display)?;
    rt.set_input(thread)
        .map_err(|()| InputError::AlreadyStarted)
}
