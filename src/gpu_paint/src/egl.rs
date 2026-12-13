//! libEGL and libX11 are both dlopened, so the binary keeps no link dependency
//! on either.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr;

pub use khronos_egl::{Display, EGLDisplay, Enum, Int, NativeDisplayType};
use libloading::Library;

/// EGL 1.4 is the floor: `eglBindAPI`, pbuffer surfaces and
/// `eglGetProcAddress` must all resolve at load time.
pub type Egl = khronos_egl::DynamicInstance<khronos_egl::EGL1_4>;

/// # Errors
/// The reason, when `libEGL.so.1` cannot be loaded or lacks EGL 1.4.
pub fn load() -> Result<Egl, String> {
    unsafe { Egl::load_required_from_filename("libEGL.so.1") }
        .map_err(|e| format!("libEGL not available: {e}"))
}

const EGL_PLATFORM_X11_KHR: Enum = 0x31D5;
const EGL_DEVICE_EXT: Int = 0x322C;
const EGL_DRM_RENDER_NODE_FILE_EXT: Int = 0x3377;

type XDisplay = c_void;

type FnXOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut XDisplay;
type FnXCloseDisplay = unsafe extern "C" fn(*mut XDisplay) -> c_int;

type FnEglGetPlatformDisplayExt = unsafe extern "C" fn(Enum, *mut c_void, *const Int) -> EGLDisplay;
type FnEglQueryDisplayAttribExt = unsafe extern "C" fn(EGLDisplay, Int, *mut isize) -> c_uint;
type FnEglQueryDeviceStringExt = unsafe extern "C" fn(*mut c_void, Int) -> *const c_char;

struct XConnection {
    dpy: *mut XDisplay,
    close: FnXCloseDisplay,
    _lib: Library,
}

impl XConnection {
    fn open() -> Result<Self, String> {
        let lib = unsafe { Library::new("libX11.so.6") }
            .map_err(|e| format!("libX11 not available: {e}"))?;
        let open: libloading::Symbol<FnXOpenDisplay> = unsafe { lib.get(b"XOpenDisplay\0") }
            .map_err(|e| format!("XOpenDisplay missing: {e}"))?;
        let close: libloading::Symbol<FnXCloseDisplay> = unsafe { lib.get(b"XCloseDisplay\0") }
            .map_err(|e| format!("XCloseDisplay missing: {e}"))?;
        let close: FnXCloseDisplay = *close;
        let dpy = unsafe { open(ptr::null()) };
        if dpy.is_null() {
            return Err("XOpenDisplay failed (no XWayland?)".into());
        }
        Ok(Self {
            dpy,
            close,
            _lib: lib,
        })
    }
}

impl Drop for XConnection {
    fn drop(&mut self) {
        unsafe { (self.close)(self.dpy) };
    }
}

/// The EGL display of the X server `DISPLAY` names, initialised on a
/// connection it owns. Dropping it terminates the EGL display, then closes
/// the connection.
pub struct X11Display<'egl> {
    egl: &'egl Egl,
    display: Display,
    version: (Int, Int),
    // Dropped after `Drop::drop` has terminated the EGL display on it.
    _connection: XConnection,
}

impl<'egl> X11Display<'egl> {
    /// # Errors
    /// The reason, when the X server cannot be reached or its EGL display
    /// cannot be obtained or initialised.
    pub fn open(egl: &'egl Egl) -> Result<Self, String> {
        let connection = XConnection::open()?;

        let display = if let Some(fp) = egl.get_proc_address("eglGetPlatformDisplayEXT") {
            let f: FnEglGetPlatformDisplayExt = unsafe { std::mem::transmute(fp) };
            let raw = unsafe { f(EGL_PLATFORM_X11_KHR, connection.dpy, ptr::null()) };
            if raw.is_null() {
                return Err("no EGL display for X11".into());
            }
            // SAFETY: `raw` is a non-null display just returned by EGL.
            unsafe { Display::from_ptr(raw) }
        } else {
            // SAFETY: `connection.dpy` is a live Xlib display.
            let Some(display) = (unsafe { egl.get_display(connection.dpy) }) else {
                return Err("no EGL display for X11".into());
            };
            display
        };

        let version = egl
            .initialize(display)
            .map_err(|e| format!("EGL init on X11 failed: {e}"))?;

        Ok(Self {
            egl,
            display,
            version,
            _connection: connection,
        })
    }

    #[must_use]
    pub const fn display(&self) -> Display {
        self.display
    }

    /// The EGL version the display initialised at, as `(major, minor)`.
    #[must_use]
    pub const fn version(&self) -> (Int, Int) {
        self.version
    }
}

impl Drop for X11Display<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.egl.terminate(self.display) {
            tracing::debug!("eglTerminate on the X11 display failed: {e}");
        }
    }
}

/// The path of the DRM render node behind `display`, when its EGL names one.
#[must_use]
pub fn render_node_path(egl: &Egl, display: Display) -> Option<CString> {
    let query_display_ptr = egl.get_proc_address("eglQueryDisplayAttribEXT")?;
    let query_device_str_ptr = egl.get_proc_address("eglQueryDeviceStringEXT")?;
    let query_display: FnEglQueryDisplayAttribExt =
        unsafe { std::mem::transmute(query_display_ptr) };
    let query_device_str: FnEglQueryDeviceStringExt =
        unsafe { std::mem::transmute(query_device_str_ptr) };

    let mut device_attrib: isize = 0;
    let ok = unsafe { query_display(display.as_ptr(), EGL_DEVICE_EXT, &raw mut device_attrib) };
    if ok == 0 || device_attrib == 0 {
        return None;
    }
    let egl_device = device_attrib as *mut c_void;
    let node_ptr = unsafe { query_device_str(egl_device, EGL_DRM_RENDER_NODE_FILE_EXT) };
    if node_ptr.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(node_ptr) }.to_owned())
}

/// The DRM render node of the X display's EGL, as `(major, minor)`: the card
/// that display's own buffers are allocated on. `None` when the display's EGL
/// names no node, or cannot be asked.
pub(crate) fn x11_render_node() -> Option<(i64, i64)> {
    match x11_node() {
        Ok(node) => node,
        Err(msg) => {
            tracing::warn!("x11 render node: {msg}");
            None
        }
    }
}

fn x11_node() -> Result<Option<(i64, i64)>, String> {
    let egl = load()?;
    let x11 = X11Display::open(&egl)?;
    let (major, minor) = x11.version();
    tracing::info!("x11 render node: asking the X11 EGL display ({major}.{minor})");
    render_node_path(&egl, x11.display())
        .as_deref()
        .map(node_major_minor)
        .transpose()
}

fn node_major_minor(path: &CStr) -> Result<(i64, i64), String> {
    let st =
        nix::sys::stat::stat(path).map_err(|e| format!("stat {}: {e}", path.to_string_lossy()))?;
    let major = nix::sys::stat::major(st.st_rdev);
    let minor = nix::sys::stat::minor(st.st_rdev);
    let major = i64::try_from(major).map_err(|e| format!("major {major}: {e}"))?;
    let minor = i64::try_from(minor).map_err(|e| format!("minor {minor}: {e}"))?;
    Ok((major, minor))
}
