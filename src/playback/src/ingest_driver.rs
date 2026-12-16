//! Adapters wiring [`crate::ingest`] to the rest of the world.
//!
//! These are the global [`IngestState`], entry points for the mpv event
//! thread, and the side-channel callbacks (display scale, window pixels,
//! shutdown) that don't flow through the coordinator queue.

use std::sync::OnceLock;
use std::thread::{self, JoinHandle};

use jfn_mpv::{Event, PropertyValue};
use jfn_platform_abi::{ExtentError, LogicalSize, Scale, WindowStateError};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::ffi::post as post_input;
use crate::ingest::{
    IngestCtx, IngestOut, IngestState, extent_at, ingest_event_for_ffi, ingest_property_for_ffi,
};

pub use crate::ingest::IngestError;

#[derive(Debug, thiserror::Error)]
pub enum WindowModeError {
    #[error("window state: {0}")]
    WindowState(#[source] WindowStateError),
    #[error(transparent)]
    Ingest(#[from] IngestError),
}

// ---------------------------------------------------------------------
// Globals
// ---------------------------------------------------------------------

fn state() -> &'static IngestState {
    static STATE: OnceLock<IngestState> = OnceLock::new();
    STATE.get_or_init(IngestState::new)
}

/// Returned by [`jfn_playback_ingest_mpv_event_owned`] as a bitfield:
///   bit 0 — `MPV_EVENT_SHUTDOWN` reached; caller should break its loop.
pub const INGEST_FLAG_SHUTDOWN: u8 = 1;

/// The installed platform: the scale it reports, and the logical content size
/// the OS holds where the OS is the authority for it.
struct PlatformCtx<'a>(&'a dyn jfn_platform_abi::Platform);

impl IngestCtx for PlatformCtx<'_> {
    fn scale(&self) -> Result<Scale, WindowStateError> {
        self.0.scale()
    }

    fn os_logical_size(&self) -> Option<LogicalSize> {
        self.0.mpv_host().logical_content_size()
    }
}

// ---------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------

/// Returns the ingest flags and, when mpv replaced its window, the new handle.
fn dispatch(outs: Vec<IngestOut>) -> (u8, Option<i64>) {
    let mut flags = 0u8;
    let mut replaced = None;
    for o in outs {
        match o {
            IngestOut::Input(i) => post_input(i),
            IngestOut::WindowHandleChanged(id) => replaced = Some(id),
            IngestOut::WindowExtentChanged => jfn_platform_abi::notify_window_changed(),
            IngestOut::Shutdown => flags |= INGEST_FLAG_SHUTDOWN,
        }
    }
    (flags, replaced)
}

/// Hands a replaced window handle to the platform and waits for its rebind.
async fn rebind_window(replaced: Option<i64>) {
    if let Some(id) = replaced
        && let Some(lease) = jfn_platform_abi::try_lease()
    {
        lease.platform().on_window_handle_changed(id).await;
    }
}

// ---------------------------------------------------------------------
// FFI
// ---------------------------------------------------------------------

/// Last known window extent — coherent (logical, physical, scale) from
/// the most recent osd-dimensions digest.
#[must_use]
pub fn jfn_playback_window_extent() -> Option<jfn_platform_abi::WindowExtent> {
    state().window_extent()
}

/// mpv's native window handle (`window-id`) as last observed. `None` before
/// mpv's VO has created its window, and on backends where mpv embeds into a
/// host window.
#[must_use]
pub fn jfn_playback_window_id() -> Option<i64> {
    state().window_id()
}

/// # Errors
/// Fails when the event's window dimensions or scale do not name a window
/// extent.
pub async fn jfn_playback_ingest_mpv_event_owned(
    event: &Event,
    platform: &dyn jfn_platform_abi::Platform,
) -> Result<u8, IngestError> {
    let outs = ingest_event_for_ffi(event, state(), &PlatformCtx(platform))?;
    let (flags, replaced) = dispatch(outs);
    rebind_window(replaced).await;
    Ok(flags)
}

/// # Errors
/// Fails when the window state cannot be read, other than a window not yet
/// existing or stating no web offset, or when ingesting it fails.
pub fn jfn_playback_reconcile_window_mode() -> Result<(), WindowModeError> {
    match reconcile_window_mode() {
        Err(WindowModeError::WindowState(
            WindowStateError::NoWindow | WindowStateError::WebOffsetUnstated,
        )) => Ok(()),
        reconciled => reconciled,
    }
}

fn reconcile_window_mode() -> Result<(), WindowModeError> {
    let Some(lease) = jfn_platform_abi::try_lease() else {
        return Ok(());
    };
    let window = lease
        .platform()
        .window_owner()
        .source()
        .window_state()
        .map_err(WindowModeError::WindowState)?;
    post_window_mode(window.fullscreen, window.maximized)?;
    Ok(())
}

fn post_window_mode(fullscreen: bool, maximized: bool) -> Result<(), IngestError> {
    use crate::ingest::observe_id::{FULLSCREEN, WINDOW_MAX};
    let Some(lease) = jfn_platform_abi::try_lease() else {
        return Ok(());
    };
    let ctx = PlatformCtx(lease.platform());
    // Neither property reports a replaced window, so nothing is left to await.
    let outs =
        ingest_property_for_ffi(FULLSCREEN, &PropertyValue::Flag(fullscreen), state(), &ctx)?;
    let _ = dispatch(outs);
    let outs = ingest_property_for_ffi(WINDOW_MAX, &PropertyValue::Flag(maximized), state(), &ctx)?;
    let _ = dispatch(outs);
    Ok(())
}

// ---------------------------------------------------------------------
// State accessors mirroring the legacy `mpv::*` getters
// ---------------------------------------------------------------------

#[must_use]
pub fn jfn_playback_fullscreen() -> bool {
    state().fullscreen()
}

#[must_use]
pub fn jfn_playback_window_maximized() -> bool {
    state().window_maximized()
}

/// Rebuilds the window extent from the scale the platform reports now and
/// the host's current logical content size, then wakes the window-changed
/// subscribers.
///
/// `false` when neither a logical content size nor a stored
/// extent is available.
#[derive(Debug, thiserror::Error)]
pub enum RescaleError {
    #[error("window scale: {0}")]
    Scale(#[from] WindowStateError),
    #[error(transparent)]
    Extent(#[from] ExtentError),
}

/// # Errors
/// Fails when the platform reports no scale or the size names no extent at it.
pub fn jfn_playback_rescale_window_extent() -> Result<bool, RescaleError> {
    let Some(lease) = jfn_platform_abi::try_lease() else {
        return Ok(false);
    };
    let plat = lease.platform();
    let logical = match plat.mpv_host().logical_content_size() {
        Some(logical) => logical,
        None => match state().window_extent() {
            Some(extent) => extent.logical(),
            None => return Ok(false),
        },
    };
    let extent = extent_at(plat.scale()?, logical)?;
    state().set_window_extent(extent);
    jfn_platform_abi::notify_window_changed();
    Ok(true)
}

#[must_use]
pub fn jfn_playback_display_hz() -> f64 {
    state().display_hz()
}

/// Seed the display-hz cache from a synchronous probe (call only from a
/// non-event context — sync mpv property reads from inside the event
/// thread deadlock).
pub fn jfn_playback_set_display_hz(hz: f64) {
    state().set_display_hz(hz);
}

// ---------------------------------------------------------------------
// Property observation + sync seed
// ---------------------------------------------------------------------

/// Display-backend discriminants: `plat().display() as u8`, from
/// [`jfn_platform_abi::DisplayBackend`].
pub const BACKEND_WAYLAND: u8 = jfn_platform_abi::DisplayBackend::Wayland as u8;
pub const BACKEND_X11: u8 = jfn_platform_abi::DisplayBackend::X11 as u8;
pub const BACKEND_WINDOWS: u8 = jfn_platform_abi::DisplayBackend::Windows as u8;

/// Register the property observations whose IDs are dispatched by the
/// ingest layer.
///
/// Backend selection skips `osd-dimensions`, `fullscreen`,
/// `window-maximized` and `window-id` on Wayland, X11 and Windows — the
/// app owns the toplevel there, so the host window feeds dims and mode through the native
/// [`jfn_platform_abi::WindowSource`] (via `notify_window_changed` →
/// `jfn_playback_reconcile_window_mode`) instead, and mpv's own properties
/// either never change (mode) or describe an embedded child, not the
/// window.
///
/// Requires `jfn_mpv_handle_init` to have succeeded; returns false if
/// the handle is missing.
#[must_use]
pub fn jfn_playback_observe_mpv_properties(backend: u8) -> bool {
    use crate::ingest::observe_id::{
        CACHE_STATE, CORE_IDLE, DISPLAY_FPS, DURATION, FULLSCREEN, OSD_DIMS, PAUSE,
        PAUSED_FOR_CACHE, SEEKING, SPEED, TIME_POS, VIDEO_FRAME_INFO, WINDOW_ID, WINDOW_MAX,
    };
    use jfn_mpv::sys::mpv_format;

    let Some(raw) = jfn_mpv::boot::current_raw_handle() else {
        return false;
    };

    // window-id precedes osd-dimensions so the platform's window handle
    // resolves before the first digest asks the platform for scale.
    let pairs: &[(u64, &std::ffi::CStr, mpv_format::Type)] = &[
        (WINDOW_ID, c"window-id", mpv_format::MPV_FORMAT_INT64),
        (OSD_DIMS, c"osd-dimensions", mpv_format::MPV_FORMAT_NODE),
        (FULLSCREEN, c"fullscreen", mpv_format::MPV_FORMAT_FLAG),
        (PAUSE, c"pause", mpv_format::MPV_FORMAT_FLAG),
        (TIME_POS, c"time-pos", mpv_format::MPV_FORMAT_DOUBLE),
        (DURATION, c"duration", mpv_format::MPV_FORMAT_DOUBLE),
        (SPEED, c"speed", mpv_format::MPV_FORMAT_DOUBLE),
        (SEEKING, c"seeking", mpv_format::MPV_FORMAT_FLAG),
        (DISPLAY_FPS, c"display-fps", mpv_format::MPV_FORMAT_DOUBLE),
        (
            CACHE_STATE,
            c"demuxer-cache-state",
            mpv_format::MPV_FORMAT_NODE,
        ),
        (WINDOW_MAX, c"window-maximized", mpv_format::MPV_FORMAT_FLAG),
        (
            PAUSED_FOR_CACHE,
            c"paused-for-cache",
            mpv_format::MPV_FORMAT_FLAG,
        ),
        (CORE_IDLE, c"core-idle", mpv_format::MPV_FORMAT_FLAG),
        (
            VIDEO_FRAME_INFO,
            c"video-frame-info",
            mpv_format::MPV_FORMAT_NODE,
        ),
    ];

    for &(id, name, fmt) in pairs {
        if matches!(backend, BACKEND_WAYLAND | BACKEND_X11 | BACKEND_WINDOWS)
            && matches!(id, OSD_DIMS | FULLSCREEN | WINDOW_MAX | WINDOW_ID)
        {
            continue;
        }
        unsafe { jfn_mpv::sys::mpv_observe_property(raw, id, name.as_ptr(), fmt) };
    }
    true
}

/// Sync mpv read for `display-fps`; seeds the `display_hz` cache from a
/// non-event context. Must not be called from inside an mpv event
/// callback — sync property reads from the event thread deadlock.
///
/// No-op if the handle isn't initialized or the property is unavailable.
pub fn jfn_playback_seed_display_hz_sync() {
    let Some(raw) = jfn_mpv::boot::current_raw_handle() else {
        return;
    };
    let mut fps: f64 = 0.0;
    let rc = unsafe {
        jfn_mpv::sys::mpv_get_property(
            raw,
            c"display-fps".as_ptr(),
            jfn_mpv::sys::mpv_format::MPV_FORMAT_DOUBLE,
            (&raw mut fps).cast::<std::ffi::c_void>(),
        )
    };
    if rc >= 0 && fps > 0.0 {
        state().set_display_hz(fps);
    }
}

// ---------------------------------------------------------------------
// Rust-owned mpv event thread
// ---------------------------------------------------------------------

type FullscreenHandler = Box<dyn Fn(bool) + Send + Sync + 'static>;
type ShutdownHandler = Box<dyn Fn() + Send + Sync + 'static>;

fn fullscreen_handler_slot() -> &'static parking_lot::Mutex<Option<FullscreenHandler>> {
    static SLOT: OnceLock<parking_lot::Mutex<Option<FullscreenHandler>>> = OnceLock::new();
    SLOT.get_or_init(|| parking_lot::Mutex::new(None))
}

fn shutdown_handler_slot() -> &'static parking_lot::Mutex<Option<ShutdownHandler>> {
    static SLOT: OnceLock<parking_lot::Mutex<Option<ShutdownHandler>>> = OnceLock::new();
    SLOT.get_or_init(|| parking_lot::Mutex::new(None))
}

struct EventThread {
    events: jfn_mpv::EventLoop,
    join: Option<JoinHandle<()>>,
}

fn event_thread_slot() -> &'static parking_lot::Mutex<Option<EventThread>> {
    static SLOT: OnceLock<parking_lot::Mutex<Option<EventThread>>> = OnceLock::new();
    SLOT.get_or_init(|| parking_lot::Mutex::new(None))
}

/// Install the platform fullscreen-state thunk. Invoked from the Rust
/// event thread when the `fullscreen` property changes.
pub fn jfn_playback_set_fullscreen_handler<F: Fn(bool) + Send + Sync + 'static>(cb: F) {
    *fullscreen_handler_slot().lock() = Some(Box::new(cb));
}

/// Install the `MPV_EVENT_SHUTDOWN` handler.
pub fn jfn_playback_set_shutdown_handler<F: Fn() + Send + Sync + 'static>(cb: F) {
    *shutdown_handler_slot().lock() = Some(Box::new(cb));
}

/// Spawn the [`jfn_mpv::EventLoop`] drain thread plus the ingest
/// consumer thread that reads its receiver and routes each event through
/// the same path [`jfn_playback_ingest_mpv_event_owned`] uses.
///
/// Returns
/// `false` if the handle is not yet initialized or the threads are
/// already running.
#[must_use]
pub fn jfn_playback_start_mpv_event_thread(
    shared: &tokio::runtime::Handle,
    theme_color: tokio::sync::watch::Receiver<jfn_color::Rgb>,
) -> bool {
    let mut guard = event_thread_slot().lock();
    if guard.is_some() {
        return false;
    }
    let Some(handle) = jfn_mpv::boot::current_handle() else {
        return false;
    };
    // The ingest thread's private runtime; the timer is for the platform's
    // bounded rebind to a replaced window.
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[playback] failed to build mpv ingest runtime: {e}");
            return false;
        }
    };
    let (events, rx) = match jfn_mpv::EventLoop::spawn(handle, shared, theme_color) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("[playback] failed to spawn mpv event loop: {e}");
            return false;
        }
    };
    let join = match thread::Builder::new()
        .name("jfn-mpv-ingest".into())
        .spawn(move || rt.block_on(ingest_events(rx)))
    {
        Ok(join) => join,
        Err(e) => {
            eprintln!("[playback] failed to spawn jfn-mpv-ingest thread: {e}");
            return false;
        }
    };
    *guard = Some(EventThread {
        events,
        join: Some(join),
    });
    true
}

/// Stop the drain loop, then join the ingest thread. Idempotent.
///
/// # Errors
/// Fails with the panic of either thread.
pub fn jfn_playback_stop_mpv_event_thread() -> std::thread::Result<()> {
    let entry = event_thread_slot().lock().take();
    let Some(mut t) = entry else { return Ok(()) };
    let events = t.events.stop();
    let ingest = t.join.take().map_or(Ok(()), std::thread::JoinHandle::join);
    events.and(ingest)
}

/// Body of the ingest thread. It makes synchronous platform calls, so it
/// keeps its own thread; the body is one async loop on that thread's private
/// runtime.
async fn ingest_events(mut rx: UnboundedReceiver<Event>) {
    while let Some(event) = rx.recv().await {
        if let Event::PropertyChange { id, ref value, .. } = event
            && id == crate::ingest::observe_id::FULLSCREEN
            && let PropertyValue::Flag(f) = value
            && let Some(cb) = fullscreen_handler_slot().lock().as_ref()
        {
            cb(*f);
        }
        let Some(lease) = jfn_platform_abi::try_lease() else {
            return;
        };
        match ingest_event_for_ffi(&event, state(), &PlatformCtx(lease.platform())) {
            Ok(outs) => {
                let (flags, replaced) = dispatch(outs);
                rebind_window(replaced).await;
                if flags & INGEST_FLAG_SHUTDOWN != 0 {
                    if let Some(cb) = shutdown_handler_slot().lock().as_ref() {
                        cb();
                    }
                    return;
                }
            }
            Err(e) => tracing::error!(target: "mpv", "{e}"),
        }
    }
}
