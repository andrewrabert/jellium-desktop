//! Safe wrapper for `mpv_handle`.
//!
//! Owns the underlying mpv instance via RAII; `Drop` calls
//! `mpv_terminate_destroy`. All methods are typed via the `Format` trait
//! so callers don't deal with `mpv_format` directly.

use crate::command::Command;
use crate::error::{Error, Result, check};
use crate::event::Event;
use crate::log::LogLevel;
use crate::node::{DecodeError, Node, text_from_raw};
use crate::property::{Flag, Format};
use crate::sys;
use parking_lot::Mutex;
use std::ffi::{CString, NulError};
use std::mem::ManuallyDrop;
use std::ops::Deref;
use std::os::raw::{c_char, c_void};
use std::ptr;

/// Type alias for the user-supplied wakeup callback. libmpv invokes this
/// on an arbitrary thread when new events are queued.
pub type WakeupCallback = Box<dyn Fn() + Send + Sync + 'static>;

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error(transparent)]
    Mpv(#[from] Error),
    #[error(transparent)]
    Decode(#[from] DecodeError),
}

/// Safe owner of an `mpv_handle`.
///
/// libmpv documents the handle as thread-safe for command/property
/// invocations from any thread, so `Handle: Send + Sync`. The wakeup
/// callback may fire on any thread.
pub struct Handle {
    raw: *mut sys::mpv_handle,
    /// Heap-allocated wakeup callback. The outer `Box` gives the
    /// trampoline pointer a stable address that survives moving `Handle`
    /// itself (e.g. into a static slot) — registering an address inside
    /// `Handle`'s own storage would dangle the moment the value moves.
    /// libmpv guarantees no more callbacks fire after
    /// `mpv_terminate_destroy` returns.
    wakeup: Mutex<Option<Box<WakeupCallback>>>,
}

// SAFETY: libmpv handle methods are thread-safe per documentation.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    /// Construct a fresh uninitialized handle via `mpv_create`. Apply
    /// options with `set_option*`, then call `initialize()`.
    ///
    /// # Errors
    /// `MPV_ERROR_NOMEM` when `mpv_create` returns no handle.
    pub fn create() -> Result<Self> {
        let raw = unsafe { sys::mpv_create() };
        if raw.is_null() {
            // mpv_create returns NULL only on allocation failure or
            // unrecoverable init error; no error code is available.
            return Err(Error::new(sys::mpv_error::MPV_ERROR_NOMEM));
        }
        Ok(Self {
            raw,
            wakeup: Mutex::new(None),
        })
    }

    /// # Errors
    /// The libmpv error `mpv_initialize` reports.
    pub fn initialize(&self) -> Result<()> {
        check(unsafe { sys::mpv_initialize(self.raw) })
    }

    /// Explicitly destroy the handle. After this returns, the `Handle` is
    /// inert; `Drop` is a no-op. Use on platforms where the dtor can't run
    /// at scope exit (e.g. macOS GCD deadlock on main thread).
    pub fn terminate_destroy(&mut self) {
        if !self.raw.is_null() {
            unsafe { sys::mpv_terminate_destroy(self.raw) };
            self.raw = ptr::null_mut();
            // Drop the callback box; libmpv guarantees no further wakeups.
            self.wakeup.lock().take();
        }
    }

    pub const fn raw(&self) -> *mut sys::mpv_handle {
        self.raw
    }

    // -----------------------------------------------------------------
    // Options (must be called before initialize)
    // -----------------------------------------------------------------

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte, or the libmpv error for the option write.
    pub fn set_option<T: Format + Copy>(&self, name: &str, value: T) -> Result<()> {
        let c = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        let mut v = value;
        check(unsafe {
            sys::mpv_set_option(
                self.raw,
                c.as_ptr(),
                T::MPV_FORMAT,
                (&raw mut v).cast::<c_void>(),
            )
        })
    }

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte, or the libmpv error for the option write.
    pub fn set_option_flag(&self, name: &str, value: bool) -> Result<()> {
        let mut v: i32 = i32::from(value);
        let c = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        check(unsafe {
            sys::mpv_set_option(
                self.raw,
                c.as_ptr(),
                Flag::MPV_FORMAT,
                (&raw mut v).cast::<c_void>(),
            )
        })
    }

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` or `value` contains a NUL byte, or the libmpv error for the option write.
    pub fn set_option_string(&self, name: &str, value: &str) -> Result<()> {
        let n = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        let v = CString::new(value)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        check(unsafe { sys::mpv_set_option_string(self.raw, n.as_ptr(), v.as_ptr()) })
    }

    // -----------------------------------------------------------------
    // Properties (sync)
    // -----------------------------------------------------------------

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte, or the libmpv error for the property read.
    pub fn get_property<T: Format + Copy + Default>(&self, name: &str) -> Result<T> {
        let n = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        let mut out: T = T::default();
        check(unsafe {
            sys::mpv_get_property(
                self.raw,
                n.as_ptr(),
                T::MPV_FORMAT,
                (&raw mut out).cast::<c_void>(),
            )
        })?;
        Ok(out)
    }

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte, or the libmpv error for the property read.
    pub fn get_property_flag(&self, name: &str) -> Result<bool> {
        let n = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        let mut out: i32 = 0;
        check(unsafe {
            sys::mpv_get_property(
                self.raw,
                n.as_ptr(),
                Flag::MPV_FORMAT,
                (&raw mut out).cast::<c_void>(),
            )
        })?;
        Ok(out != 0)
    }

    /// Fetch a property as an owned [`Node`]. libmpv's `mpv_node` payload is
    /// copied into Rust ownership, then `mpv_free_node_contents` is called
    /// before returning.
    ///
    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte, the libmpv error for the property read, or a tree that has no owned Rust form.
    pub fn get_property_node(&self, name: &str) -> std::result::Result<Node, ReadError> {
        let n = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        let mut raw: sys::mpv_node = unsafe { std::mem::zeroed() };
        check(unsafe {
            sys::mpv_get_property(
                self.raw,
                n.as_ptr(),
                sys::mpv_format::MPV_FORMAT_NODE,
                (&raw mut raw).cast::<c_void>(),
            )
        })?;
        let owned = unsafe { Node::from_raw(&raw const raw) };
        unsafe { sys::mpv_free_node_contents(&raw mut raw) };
        Ok(owned?)
    }

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte; `MPV_ERROR_PROPERTY_UNAVAILABLE` when libmpv returns no string; a string that is not UTF-8.
    pub fn get_property_string(&self, name: &str) -> std::result::Result<String, ReadError> {
        let n = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        let p = unsafe { sys::mpv_get_property_string(self.raw, n.as_ptr()) };
        if p.is_null() {
            return Err(Error::new(sys::mpv_error::MPV_ERROR_PROPERTY_UNAVAILABLE).into());
        }
        let s = unsafe { text_from_raw(p) };
        unsafe { sys::mpv_free(p.cast::<c_void>()) };
        Ok(s.map_err(DecodeError::from)?)
    }

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte, or the libmpv error for the property write.
    pub fn set_property_flag(&self, name: &str, value: bool) -> Result<()> {
        let mut v: i32 = i32::from(value);
        let n = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        check(unsafe {
            sys::mpv_set_property(
                self.raw,
                n.as_ptr(),
                Flag::MPV_FORMAT,
                (&raw mut v).cast::<c_void>(),
            )
        })
    }

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` or `value` contains a NUL byte, or the libmpv error for the property write.
    pub fn set_property_string(&self, name: &str, value: &str) -> Result<()> {
        let n = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        let v = CString::new(value)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        check(unsafe { sys::mpv_set_property_string(self.raw, n.as_ptr(), v.as_ptr()) })
    }

    // -----------------------------------------------------------------
    // Properties (async)
    // -----------------------------------------------------------------

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte, or the libmpv error for queueing the write.
    pub fn set_property_async<T: Format + Copy>(
        &self,
        reply: u64,
        name: &str,
        value: T,
    ) -> Result<()> {
        let n = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        let mut v = value;
        check(unsafe {
            sys::mpv_set_property_async(
                self.raw,
                reply,
                n.as_ptr(),
                T::MPV_FORMAT,
                (&raw mut v).cast::<c_void>(),
            )
        })
    }

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte, or the libmpv error for queueing the write.
    pub fn set_property_flag_async(&self, reply: u64, name: &str, value: bool) -> Result<()> {
        let n = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        let mut v: i32 = i32::from(value);
        check(unsafe {
            sys::mpv_set_property_async(
                self.raw,
                reply,
                n.as_ptr(),
                Flag::MPV_FORMAT,
                (&raw mut v).cast::<c_void>(),
            )
        })
    }

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` or `value` contains a NUL byte, or the libmpv error for queueing the write.
    pub fn set_property_string_async(&self, reply: u64, name: &str, value: &str) -> Result<()> {
        let n = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        // libmpv's MPV_FORMAT_STRING takes a `const char**` pointing at a
        // C string; copy the value into a CString so it survives the call.
        let v = CString::new(value)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        let mut ptr_value: *const c_char = v.as_ptr();
        check(unsafe {
            sys::mpv_set_property_async(
                self.raw,
                reply,
                n.as_ptr(),
                sys::mpv_format::MPV_FORMAT_STRING,
                (&raw mut ptr_value).cast::<c_void>(),
            )
        })
    }

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte, or the libmpv error for queueing the read.
    pub fn request_property(
        &self,
        reply: u64,
        name: &str,
        format: sys::mpv_format::Type,
    ) -> Result<()> {
        let n = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        check(unsafe { sys::mpv_get_property_async(self.raw, reply, n.as_ptr(), format) })
    }

    // -----------------------------------------------------------------
    // Property observation
    // -----------------------------------------------------------------

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte, or the libmpv error for registering the observer.
    pub fn observe_property(
        &self,
        reply: u64,
        name: &str,
        format: sys::mpv_format::Type,
    ) -> Result<()> {
        let n = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        check(unsafe { sys::mpv_observe_property(self.raw, reply, n.as_ptr(), format) })
    }

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte, or the libmpv error for registering the observer.
    pub fn observe_property_typed<T: Format>(&self, reply: u64, name: &str) -> Result<()> {
        self.observe_property(reply, name, T::MPV_FORMAT)
    }

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte, or the libmpv error for registering the observer.
    pub fn observe_property_node(&self, reply: u64, name: &str) -> Result<()> {
        self.observe_property(reply, name, sys::mpv_format::MPV_FORMAT_NODE)
    }

    // -----------------------------------------------------------------
    // Commands
    // -----------------------------------------------------------------

    /// # Errors
    /// The libmpv error for the command.
    pub fn command(&self, cmd: &Command) -> Result<()> {
        check(unsafe { sys::mpv_command(self.raw, cmd.as_ptr()) })
    }

    /// # Errors
    /// The libmpv error for queueing the command.
    pub fn command_async(&self, reply: u64, cmd: &Command) -> Result<()> {
        check(unsafe { sys::mpv_command_async(self.raw, reply, cmd.as_ptr()) })
    }

    // -----------------------------------------------------------------
    // Hooks
    // -----------------------------------------------------------------

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `name` contains a NUL byte, or the libmpv error for registering the hook.
    pub fn hook_add(&self, reply: u64, name: &str, priority: i32) -> Result<()> {
        let n = CString::new(name)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        check(unsafe { sys::mpv_hook_add(self.raw, reply, n.as_ptr(), priority) })
    }

    /// Let mpv go on past the hook an [`Event::Hook`] announced.
    ///
    /// # Errors
    /// The libmpv error for continuing the hook.
    pub fn hook_continue(&self, hook: u64) -> Result<()> {
        check(unsafe { sys::mpv_hook_continue(self.raw, hook) })
    }

    // -----------------------------------------------------------------
    // Events
    // -----------------------------------------------------------------

    /// Block (or wait up to `timeout` seconds; negative = forever) for the
    /// next event. Returns owned `Event`; the underlying `mpv_event`
    /// pointer is consumed before this returns.
    ///
    /// # Errors
    /// Fails when the event has no owned Rust form.
    pub fn wait_event(&self, timeout: f64) -> std::result::Result<Event, DecodeError> {
        let raw = unsafe { sys::mpv_wait_event(self.raw, timeout) };
        unsafe { Event::from_raw(raw) }
    }

    pub fn wakeup(&self) {
        unsafe { sys::mpv_wakeup(self.raw) };
    }

    /// Install a Rust closure as the wakeup callback. Replaces any prior
    /// callback. The closure may be invoked on arbitrary threads.
    pub fn set_wakeup_callback<F>(&self, cb: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        let cb: WakeupCallback = Box::new(cb);
        let boxed: Box<WakeupCallback> = Box::new(cb);
        let ptr = (&raw const *boxed).cast_mut().cast::<c_void>();
        let mut slot = self.wakeup.lock();
        unsafe { sys::mpv_set_wakeup_callback(self.raw, Some(wakeup_trampoline), ptr) };
        *slot = Some(boxed);
    }

    /// # Errors
    /// The libmpv error for the log-level request.
    pub fn request_log_messages(&self, level: LogLevel) -> Result<()> {
        check(unsafe { sys::mpv_request_log_messages(self.raw, level.as_token().as_ptr()) })
    }
}

unsafe extern "C" fn wakeup_trampoline(data: *mut c_void) {
    if data.is_null() {
        return;
    }
    let cb = unsafe { &*(data as *const WakeupCallback) };
    cb();
}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // mpv_terminate_destroy blocks until in-flight callbacks return.
            // After it returns, libmpv promises no further wakeup invocations,
            // so the boxed callback can be safely dropped via `wakeup`'s Drop.
            unsafe { sys::mpv_terminate_destroy(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}

pub struct WeakClient(ManuallyDrop<Handle>);

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("client name: {0}")]
    Name(#[from] NulError),
    #[error("mpv created no client named {0}")]
    NotCreated(String),
}

impl Handle {
    pub(crate) fn weak_client(&self, name: &str) -> std::result::Result<WeakClient, ClientError> {
        let c_name = CString::new(name)?;
        let raw = unsafe { sys::mpv_create_weak_client(self.raw, c_name.as_ptr()) };
        if raw.is_null() {
            return Err(ClientError::NotCreated(name.to_owned()));
        }
        Ok(WeakClient(ManuallyDrop::new(Self {
            raw,
            wakeup: Mutex::new(None),
        })))
    }
}

impl Deref for WeakClient {
    type Target = Handle;

    fn deref(&self) -> &Handle {
        &self.0
    }
}

impl Drop for WeakClient {
    fn drop(&mut self) {
        unsafe { sys::mpv_destroy(self.0.raw) };
    }
}
