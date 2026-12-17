use std::ffi::c_void;
use std::os::unix::net::UnixStream;
use std::ptr::NonNull;

use parking_lot::Mutex;
use wayland_backend::client::Backend;

/// The app-side `wl_display`. Sharing the raw pointer across threads is sound:
/// libwayland's display is internally synchronized and the app already drives it
/// from the root thread. Callers take the raw pointer only at the FFI boundary
/// via [`AppDisplay::as_ptr`], keeping the ownership contract in the type.
#[derive(Clone, Copy)]
pub struct AppDisplay(NonNull<c_void>);
unsafe impl Send for AppDisplay {}
unsafe impl Sync for AppDisplay {}

impl AppDisplay {
    pub(crate) const fn as_ptr(self) -> *mut c_void {
        self.0.as_ptr()
    }
}

/// `Unattempted` retries on the next call; `Failed` does not. Only a missing
/// fd (proxy hasn't published the client fd yet) stays `Unattempted` — once
/// `Backend::connect` runs it has consumed the fd, so its result is terminal
/// either way.
enum DisplayState {
    Unattempted,
    /// The backend owns the connection for the process lifetime; dropping it
    /// would disconnect the display CEF and mpv hold pointers to.
    Connected {
        display: AppDisplay,
        _backend: Backend,
    },
    Failed(AppDisplayError),
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
pub enum AppDisplayError {
    #[error("the mpv proxy has published no client fd for the app")]
    NoClientFd,
    #[error("libwayland-client could not be loaded")]
    NoWaylandLib,
    #[error("libwayland-client returned a null wl_display")]
    NullDisplay,
}

pub struct AppConn {
    display: Mutex<DisplayState>,
}

impl AppConn {
    pub(crate) const fn new() -> Self {
        Self {
            display: Mutex::new(DisplayState::Unattempted),
        }
    }
}

pub fn app_display(rt: &crate::runtime::WlRuntime) -> Result<AppDisplay, AppDisplayError> {
    let mut state = rt.app_conn().display.lock();
    match &*state {
        DisplayState::Connected { display, .. } => return Ok(*display),
        DisplayState::Failed(error) => return Err(*error),
        DisplayState::Unattempted => {}
    }
    let fd = rt
        .proxy()
        .take_app_client_fd()
        .ok_or(AppDisplayError::NoClientFd)?;
    let connected = Backend::connect(UnixStream::from(fd))
        .map_err(|_| AppDisplayError::NoWaylandLib)
        .and_then(|backend| {
            NonNull::new(backend.display_ptr().cast::<c_void>())
                .map(|display| (AppDisplay(display), backend))
                .ok_or(AppDisplayError::NullDisplay)
        });
    let (wl_display, backend) = match connected {
        Ok(connected) => connected,
        Err(error) => {
            *state = DisplayState::Failed(error);
            return Err(error);
        }
    };
    tracing::info!(target: "Main", "app_display: connected -> {:p}", wl_display.as_ptr());
    *state = DisplayState::Connected {
        display: wl_display,
        _backend: backend,
    };
    drop(state);
    Ok(wl_display)
}
