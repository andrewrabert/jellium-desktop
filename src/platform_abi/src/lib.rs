//! `Platform` trait + the process owner `jfn_app_main` holds.
//!
//! Each backend crate (`jfn-wayland`, `jfn-x11`, `jfn-macos`, `jfn-windows`)
//! returns a concrete type implementing this trait via its
//! `make_*_platform()` factory. The binary hands the chosen backend to
//! [`PreparedPlatform::claim`].
//!
//! `JfnRect` stays `#[repr(C)]` because CEF's `OnAcceleratedPaint` accel-paint
//! info hands it across the C ABI surface; the popup request and other
//! payloads are plain Rust.

#![allow(non_snake_case)]

use parking_lot::Mutex;
use std::ffi::{c_int, c_void};
use std::path::{Path, PathBuf};

pub mod blocking;
pub use blocking::BlockingError;
pub mod cef_host;
pub mod geometry;
pub mod instance;
pub mod media_sink;
pub mod menu;
pub mod mpv_host;
pub mod osr_popup;
pub mod paint;
#[cfg_attr(unix, path = "process_unix.rs")]
#[cfg_attr(not(unix), path = "process_other.rs")]
mod process;
pub mod selection;
#[cfg_attr(unix, path = "signal_unix.rs")]
#[cfg_attr(not(unix), path = "signal_other.rs")]
mod signal;
mod subscriptions;
pub mod visibility;
pub mod window_owner;
pub mod window_source;

pub use cef_host::CefHost;
pub use geometry::{
    BootGeometry, COVERED_SCALES, ExtentError, LogicalPoint, LogicalSize, MpvPlacement, MpvScreen,
    Overlay, PhysicalPoint, PhysicalSize, PlacedGeometry, PointsToPixelsError, Scale, ScreenName,
    SurfaceSize, TargetScreen, Unrepresentable, WebPoint, WindowBasis, WindowExtent,
    WindowGeometry, WindowPlacement, WindowPoint, WindowPos, points_to_pixels, web_top,
};
pub use instance::{Instance, InstanceId};
pub use jfn_gpu_paint::DamageRect as JfnRect;
pub use jfn_gpu_paint::WindowTarget;
pub use media_sink::MediaSink;
pub use menu::{
    Generation, MenuClose, MenuDelivery, MenuHandle, MenuHideError, MenuHost, MenuItem, MenuItemId,
    MenuKind, MenuMetrics, MenuOpenError, MenuOutcome, MenuPaint, MenuPlacement, MenuRequest,
    MenuScript, MenuSelection, MenuShutdownError, PopupSurface, menu_has_selectable,
    menu_initial_row, menu_scripts,
};
pub use mpv_host::{DefaultMpvHost, MpvHost, VoPump, VoWait};
pub use osr_popup::{NoOsrPopup, OsrPopupSurface};
pub use paint::{Content, FrameRetry, FrameSource, PaintFrame, Presented, Superseded};
pub use selection::{OnText, PrimarySelection};
pub use visibility::{Ack, Visibility, VisibilityCommit};
pub use window_owner::{AppCreatedWindow, MpvBootWindow, MpvCreatedWindow, WindowOwner};
pub use window_source::{
    WindowChanges, WindowSource, WindowState, WindowStateError, WindowSubscription,
};

/// Preserves the process's SIGINT/SIGTERM dispositions across a scope.
///
/// `chrome/browser/chrome_browser_main_posix.cc` installs SIGINT/SIGTERM
/// handlers during `CefInitialize`, and that path is NOT gated by
/// `disable_signal_handlers`. Snapshot the caller's handlers on
/// construction and restore them on drop, confining Chromium's installs to
/// the guarded window. No-op off unix.
pub use signal::SignalGuard;

#[derive(Default)]
pub struct MainThreadPark(tokio::sync::Notify);

impl MainThreadPark {
    pub async fn released(&self) {
        self.0.notified().await;
        self.0.notify_one();
    }

    pub fn release(&self) {
        self.0.notify_one();
    }
}

/// Fixed `cef_cursor_type_t` shapes. `CT_CUSTOM` (a bitmap) and the `CT_DND_*`
/// cursors are excluded — listing them here would map a non-fixed cursor to a
/// fixed shape.
pub mod cursor {
    use cef::sys::cef_cursor_type_t as ct;

    macro_rules! cursor_shape {
        ($($variant:ident = $ct:ident),* $(,)?) => {
            #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
            #[repr(i32)]
            pub enum CursorShape {
                $($variant = ct::$ct as i32,)*
            }

            impl CursorShape {
                pub const fn from_cef(raw: i32) -> Option<Self> {
                    $(if raw == ct::$ct as i32 { return Some(Self::$variant); })*
                    None
                }

                pub const fn as_raw(self) -> i32 {
                    self as i32
                }
            }
        };
    }

    cursor_shape! {
        Pointer = CT_POINTER,
        Cross = CT_CROSS,
        Hand = CT_HAND,
        IBeam = CT_IBEAM,
        Wait = CT_WAIT,
        Help = CT_HELP,
        EastResize = CT_EASTRESIZE,
        NorthResize = CT_NORTHRESIZE,
        NorthEastResize = CT_NORTHEASTRESIZE,
        NorthWestResize = CT_NORTHWESTRESIZE,
        SouthResize = CT_SOUTHRESIZE,
        SouthEastResize = CT_SOUTHEASTRESIZE,
        SouthWestResize = CT_SOUTHWESTRESIZE,
        WestResize = CT_WESTRESIZE,
        NorthSouthResize = CT_NORTHSOUTHRESIZE,
        EastWestResize = CT_EASTWESTRESIZE,
        NorthEastSouthWestResize = CT_NORTHEASTSOUTHWESTRESIZE,
        NorthWestSouthEastResize = CT_NORTHWESTSOUTHEASTRESIZE,
        ColumnResize = CT_COLUMNRESIZE,
        RowResize = CT_ROWRESIZE,
        MiddlePanning = CT_MIDDLEPANNING,
        EastPanning = CT_EASTPANNING,
        NorthPanning = CT_NORTHPANNING,
        NorthEastPanning = CT_NORTHEASTPANNING,
        NorthWestPanning = CT_NORTHWESTPANNING,
        SouthPanning = CT_SOUTHPANNING,
        SouthEastPanning = CT_SOUTHEASTPANNING,
        SouthWestPanning = CT_SOUTHWESTPANNING,
        WestPanning = CT_WESTPANNING,
        Move = CT_MOVE,
        VerticalText = CT_VERTICALTEXT,
        Cell = CT_CELL,
        ContextMenu = CT_CONTEXTMENU,
        Alias = CT_ALIAS,
        Progress = CT_PROGRESS,
        NoDrop = CT_NODROP,
        Copy = CT_COPY,
        None = CT_NONE,
        NotAllowed = CT_NOTALLOWED,
        ZoomIn = CT_ZOOMIN,
        ZoomOut = CT_ZOOMOUT,
        Grab = CT_GRAB,
        Grabbing = CT_GRABBING,
        MiddlePanningVertical = CT_MIDDLE_PANNING_VERTICAL,
        MiddlePanningHorizontal = CT_MIDDLE_PANNING_HORIZONTAL,
    }
}

/// Canonical `cef_event_flags_t` modifier bits — the single source of truth
/// for the CEF `EVENTFLAG_*` masks that flow through key/mouse dispatch.
///
/// Derived from the generated CEF bindings (a newtype with associated
/// constants) so backends import these instead of hand-copying bit shifts
/// that can silently drift. Typed `u32` to match the dispatch ABI.
pub mod event_flags {
    use cef::sys::cef_event_flags_t as ef;

    macro_rules! flag_consts {
        ($($name:ident),* $(,)?) => {
            $(pub const $name: u32 = ef::$name.0 as u32;)*
        };
    }

    flag_consts! {
        EVENTFLAG_CAPS_LOCK_ON, EVENTFLAG_SHIFT_DOWN, EVENTFLAG_CONTROL_DOWN,
        EVENTFLAG_ALT_DOWN, EVENTFLAG_LEFT_MOUSE_BUTTON, EVENTFLAG_MIDDLE_MOUSE_BUTTON,
        EVENTFLAG_RIGHT_MOUSE_BUTTON, EVENTFLAG_COMMAND_DOWN, EVENTFLAG_NUM_LOCK_ON,
        EVENTFLAG_IS_KEY_PAD, EVENTFLAG_IS_LEFT, EVENTFLAG_IS_RIGHT, EVENTFLAG_ALTGR_DOWN,
        EVENTFLAG_IS_REPEAT, EVENTFLAG_PRECISION_SCROLLING_DELTA, EVENTFLAG_SCROLL_BY_PAGE,
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum DisplayBackend {
    Wayland,
    X11,
    Windows,
    MacOS,
}

impl DisplayBackend {
    /// The modifier that means "application action" in keyboard shortcuts.
    #[must_use]
    pub const fn action_modifier_flag(self) -> u32 {
        match self {
            Self::MacOS => event_flags::EVENTFLAG_COMMAND_DOWN,
            _ => event_flags::EVENTFLAG_CONTROL_DOWN,
        }
    }

    /// Whether CEF's browser-process `MainArgs` carries the full argv for
    /// Chromium to parse. When false the caller hands CEF a clean
    /// `[argv[0]]` and pushes switches explicitly instead.
    #[must_use]
    pub const fn cef_full_browser_argv(self) -> bool {
        matches!(self, Self::Windows)
    }
}

/// Filesystem locations CEF needs written into `Settings` before
/// `CefInitialize`, resolved per platform. Each `None` field is left at
/// CEF's own default rather than cleared.
#[derive(Default)]
pub struct CefPaths {
    pub browser_subprocess_path: Option<PathBuf>,
    pub framework_dir_path: Option<PathBuf>,
    pub resources_dir_path: Option<PathBuf>,
    pub locales_dir_path: Option<PathBuf>,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum WindowDecorations {
    /// Client-side: the app draws its own titlebar in-page.
    Csd,
    Server,
    ServerThemed,
}

impl WindowDecorations {
    /// Wire/persistence contract: settings.json, the JS↔Rust IPC, and the web
    /// settings UI all speak these literals.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Csd => "csd",
            Self::Server => "server",
            Self::ServerThemed => "serverThemed",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "csd" => Some(Self::Csd),
            "server" => Some(Self::Server),
            "serverThemed" => Some(Self::ServerThemed),
            _ => None,
        }
    }
}

/// Serializes as the [`WindowDecorations::as_str`] wire literal.
impl serde::Serialize for WindowDecorations {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// The decoration mode in effect right now — the app-level projection of
/// whatever authority the platform has (on Wayland, the compositor's
/// xdg-decoration verdict).
///
/// Two-valued and total: protocol lifecycle states
/// (no such protocol, verdict pending) never cross this boundary.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum EffectiveDecorations {
    /// The app draws its own titlebar.
    ClientSide,
    /// The OS/compositor owns decorations; the app draws none.
    ServerSide,
}

/// The set of decoration modes a backend can actually honor.
///
/// CSD is a member
/// of every set — the app can always draw its own titlebar — so only the
/// server-side modes vary, and resolution against a set is total: anything
/// the set lacks falls back to CSD, which [`Self::contains`] always accepts.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct DecorationOptions {
    server: bool,
    server_themed: bool,
}

impl DecorationOptions {
    #[must_use]
    pub const fn csd_only() -> Self {
        Self {
            server: false,
            server_themed: false,
        }
    }

    #[must_use]
    pub const fn with_server(themed: bool) -> Self {
        Self {
            server: true,
            server_themed: themed,
        }
    }

    #[must_use]
    pub const fn all() -> Self {
        Self::with_server(true)
    }

    #[must_use]
    pub const fn contains(self, mode: WindowDecorations) -> bool {
        match mode {
            WindowDecorations::Csd => true,
            WindowDecorations::Server => self.server,
            WindowDecorations::ServerThemed => self.server_themed,
        }
    }

    /// Whether there is anything to choose — a CSD-only set leaves the user
    /// no decision, so the settings entry is hidden.
    #[must_use]
    pub const fn has_choice(self) -> bool {
        self.server
    }

    pub fn iter(self) -> impl Iterator<Item = WindowDecorations> {
        [
            Some(WindowDecorations::Csd),
            self.server.then_some(WindowDecorations::Server),
            self.server_themed
                .then_some(WindowDecorations::ServerThemed),
        ]
        .into_iter()
        .flatten()
    }
}

/// Idle-inhibit level.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum IdleInhibitLevel {
    None,
    System,
    Display,
}

/// Backend-allocated per-surface handle: an opaque, backend-defined id.
///
/// Callers hold it as a value and pass it back verbatim; no caller may
/// dereference it. Its representation is one machine word so it round-trips
/// losslessly through the CEF C++ layer's `void*` slot. Pointer-backed
/// backends (Wayland/Windows/macOS) bridge through [`SurfaceHandle::from_ptr`]
/// / [`SurfaceHandle::as_ptr`]; the X11 backend stores a generational id via
/// [`SurfaceHandle::from_id`] / [`SurfaceHandle::id`] and never treats it as a
/// pointer.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
#[repr(transparent)]
pub struct SurfaceHandle(*mut c_void);

// A word-sized opaque id; the wrapped pointer is never dereferenced by the ABI
// itself. Backends carry their own `unsafe impl Send` on the state they map it to.
unsafe impl Send for SurfaceHandle {}
unsafe impl Sync for SurfaceHandle {}

impl SurfaceHandle {
    /// Bridge for pointer-backed backends: wrap a backend surface pointer.
    #[must_use]
    pub const fn from_ptr(p: *mut c_void) -> Self {
        Self(p)
    }

    /// Bridge for pointer-backed backends: recover the backend surface pointer.
    #[must_use]
    pub const fn as_ptr(self) -> *mut c_void {
        self.0
    }

    /// Bridge for id-backed backends (X11): pack a generational id. The value
    /// is never dereferenced.
    #[must_use]
    pub const fn from_id(id: u64) -> Self {
        Self(id as *mut c_void)
    }

    /// Bridge for id-backed backends (X11): recover the generational id.
    #[must_use]
    pub fn id(self) -> u64 {
        self.0 as u64
    }
}

/// The gate a backend arms at the physical size a resize transition settles
/// at. Reachable only through [`Platform::resize_gate`].
pub trait ResizeGate: Send + Sync {
    fn begin(&self);

    fn end(&self);

    fn in_transition(&self) -> bool;

    fn set_expected(&self, size: PhysicalSize);
}

/// The window controls an app-drawn titlebar drives. Reachable only through
/// [`Platform::titlebar_controls`].
pub trait TitlebarControls: Send + Sync {
    fn minimize(&self);

    fn toggle_maximize(&self);

    /// Begin an interactive, compositor-driven window move. Must be called in
    /// response to a pointer button press on the titlebar drag region.
    fn start_move(&self);

    /// Begin an interactive, compositor-driven resize from the given edge.
    /// `edge` is the `xdg_toplevel` resize-edge mask: top=1, bottom=2, left=4,
    /// right=8, corners are the ORs.
    fn start_resize(&self, edge: c_int);
}

/// The future an async method of an object-safe trait returns. Its caller
/// awaits it where it was made, so it is not required to be `Send`.
pub type LocalBoxFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + 'a>>;

/// Process-wide platform handle.
///
/// A default body here expresses shared mechanism or an absence the type
/// makes total, and nothing else: every method carrying a platform answer is
/// required, so adding one fails to compile all four backends.
///
/// All methods take `&self` — backends keep their own interior mutability
/// (`Mutex`, `AtomicBool`, etc) where they need it.
pub trait Platform: Send + Sync {
    fn display(&self) -> DisplayBackend;

    fn default_window_decorations(&self) -> WindowDecorations;

    /// Decoration modes this backend can honor.
    fn window_decoration_options(&self) -> DecorationOptions;

    /// Data-only policy, valid before native initialization and after cleanup.
    /// Implementations may inspect owned configuration/capability snapshots,
    /// but must not access native resources.
    fn resolve_window_decorations(
        &self,
        configured: Option<WindowDecorations>,
    ) -> WindowDecorations {
        let wanted = configured.unwrap_or_else(|| self.default_window_decorations());
        if self.window_decoration_options().contains(wanted) {
            wanted
        } else {
            WindowDecorations::Csd
        }
    }

    /// # Errors
    /// Fails when the backend cannot be prepared for startup.
    fn early_init(&self) -> Result<(), PlatformInitError>;
    /// `mpv` is the opaque libmpv `mpv_handle` — a raw C handle, stays raw.
    /// `rt` is the shared runtime; backends spawn their tasks on it.
    /// `gpu` is the process's GPU device, which every painter the backend
    /// builds presents with.
    fn init<'a>(
        &'a self,
        access: &'a LifecycleAccess,
        rt: &'a tokio::runtime::Handle,
        gpu: std::sync::Arc<jfn_gpu_paint::Surfaces>,
        mpv: *mut c_void,
    ) -> LocalBoxFuture<'a, Result<(), PlatformInitError>>;
    fn cleanup<'a>(
        &'a self,
        access: &'a LifecycleAccess,
    ) -> LocalBoxFuture<'a, Result<(), DetachError>>;
    /// # Errors
    /// Fails when the backend cannot release host state.
    fn post_window_cleanup(&self, access: &LifecycleAccess) -> Result<(), HostReleaseError>;

    // Per-surface
    /// # Errors
    /// Fails when the platform is not initialized or the backend cannot create the native surface.
    fn alloc_web_overlay(&self) -> Result<SurfaceHandle, AllocError>;
    /// # Errors
    /// Fails when the platform is not initialized or the backend cannot create the native surface.
    fn alloc_shell_overlay(&self) -> Result<SurfaceHandle, AllocError>;
    /// The surface is freed either way.
    ///
    /// # Errors
    /// Fails when a thread that served the surface panicked.
    fn free_surface(&self, s: SurfaceHandle) -> Result<(), DetachError>;
    /// Presents `frame`, or hands it back undischarged when this surface has no
    /// commit stream for it.
    ///
    /// # Errors
    /// Hands `frame` back undischarged when this surface has no commit
    /// stream for it.
    fn surface_present<'a>(
        &self,
        s: SurfaceHandle,
        frame: PaintFrame<'a>,
    ) -> Result<Presented, PaintFrame<'a>>;
    /// Applies `size` to `s` before returning.
    fn surface_resize(&self, s: SurfaceHandle, size: SurfaceSize);
    /// The swapchain target for `s`, or `None` until the backend has created
    /// the surface's window.
    ///
    /// Calling it declares that the caller presents to `s` itself: from the
    /// first call the backend attaches no buffer to `s`, never calls
    /// [`Platform::surface_present`] on it, grabs no input on it, and gives it
    /// an empty input region.
    fn surface_window_target(&self, s: SurfaceHandle) -> Option<WindowTarget>;

    /// Notify once the native target can be queried. Synchronous backends
    /// already have their target when allocation returns. Register before
    /// querying to avoid losing a concurrent creation notification.
    fn on_surface_target_ready(&self, _s: SurfaceHandle, ready: Box<dyn FnOnce() + Send>) {
        ready();
    }

    /// Issues the commit carrying `visibility` before returning.
    fn set_surface_visibility(&self, s: SurfaceHandle, visibility: Visibility) -> VisibilityCommit;

    /// How this backend delivers `kind`; `Host` names the backend's own menu
    /// host.
    fn menu_delivery(&self, kind: MenuKind) -> MenuDelivery<'_>;

    fn osr_popup_surface(&self) -> &dyn OsrPopupSurface {
        &NoOsrPopup
    }

    /// How this platform hosts mpv's lifecycle (env prep, VO wait,
    /// teardown detach).
    fn mpv_host(&self) -> &dyn MpvHost;

    /// `Some` when the platform drives CEF's message loop itself
    /// (external pump); `None` runs CEF's multi-threaded message loop.
    fn cef_host(&self) -> Option<&dyn CefHost> {
        None
    }

    /// OS media-session integration. Non-optional — every platform has a
    /// sink.
    fn media_session(&self) -> &dyn MediaSink;

    /// # Errors
    /// Fails when the CEF resource paths cannot be resolved.
    fn cef_paths(&self) -> std::io::Result<CefPaths>;

    // Fullscreen
    /// Observed mpv native-window replacement. Hosts with an app-owned window
    /// need no rebind.
    fn on_window_handle_changed(&self, _id: i64) -> LocalBoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    /// # Errors
    /// Fails when the window refuses the fullscreen state.
    fn set_fullscreen(&self, v: bool) -> Result<(), PlatformError>;
    /// # Errors
    /// Fails when the window refuses the fullscreen state.
    fn toggle_fullscreen(&self) -> Result<(), PlatformError>;

    /// The controls an app-drawn titlebar drives, or `None` where the OS or
    /// the window manager draws the app window's titlebar.
    fn titlebar_controls(&self) -> Option<&dyn TitlebarControls>;

    /// The resize-transition gate, or `None` where this backend gates none.
    fn resize_gate(&self) -> Option<&dyn ResizeGate>;

    /// The display scale this backend reports for the app window.
    ///
    /// # Errors
    /// Fails when the window does not exist yet or reports no usable scale.
    fn scale(&self) -> Result<Scale, WindowStateError>;

    /// The display scale this backend reports for the display holding `at`,
    /// or for its own default display when `at` is `None`.
    ///
    /// # Errors
    /// Fails when the display's scale cannot be read.
    fn display_scale(&self, at: Option<WindowPos>) -> Result<Scale, PlatformError>;

    /// # Errors
    /// Fails when the window does not exist yet or its state is incoherent.
    fn window_position(&self) -> Result<Option<WindowPlacement>, WindowStateError>;

    /// Who creates the app window, and the live geometry authority for it.
    fn window_owner(&self) -> WindowOwner<'_>;

    /// # Errors
    /// Fails when the screen bounds cannot be read.
    fn clamp_window_geometry(
        &self,
        g: &WindowGeometry,
    ) -> Result<PlacedGeometry, geometry::ClampError>;

    fn pump(&self);
    /// Keep the process main thread here until [`wake_main_loop`] is called.
    fn run_main_loop(&self) -> LocalBoxFuture<'_, ()>;
    /// Release [`run_main_loop`] so main can run the teardown tail. Safe from
    /// any thread.
    fn wake_main_loop(&self);

    /// # Errors
    /// Fails when the cursor cannot be set.
    fn set_cursor(&self, shape: cursor::CursorShape) -> Result<(), PlatformError>;
    /// # Errors
    /// Fails when the inhibition cannot be requested.
    fn set_idle_inhibit(&self, level: IdleInhibitLevel) -> Result<(), PlatformError>;
    /// # Errors
    /// Fails when the titlebar cannot follow the color.
    fn follow_theme_color(
        &self,
        rt: &tokio::runtime::Handle,
        theme_color: tokio::sync::watch::Receiver<jfn_color::Rgb>,
    ) -> Result<(), PlatformError>;

    /// Whether the window-decorations setting (client-side vs server-side
    /// titlebar) applies on this platform. Gates the settings UI entry; the
    /// entry's option list comes from [`Platform::window_decoration_options`].
    fn window_decorations_supported(&self) -> bool;
    fn effective_decorations(&self) -> EffectiveDecorations;
    /// # Errors
    /// Fails when the titlebar state cannot be applied.
    fn set_titlebar_present(&self, _present: bool) -> Result<(), PlatformError> {
        Ok(())
    }

    fn shared_texture_supported(&self) -> bool;

    /// True where `CefInitialize` depends on neither platform init nor a run
    /// loop the boot wait owns, so CEF's process bring-up may run while mpv's
    /// core thread creates the VO.
    fn cef_init_precedes_mpv_window(&self) -> bool;
    /// Revises [`Platform::shared_texture_supported`] to `false` where the
    /// backend resolves the shared-texture path after init.
    fn set_shared_texture_unsupported(&self);

    /// The OS clipboard's text.
    /// `None` when it holds no text.
    ///
    /// # Errors
    /// Fails when the clipboard read cannot be started.
    fn clipboard_read_text_async(&self, on_done: OnText) -> Result<(), PlatformError>;

    /// Places `text` on the OS clipboard.
    /// A backend that cannot take the selection leaves the previous contents.
    ///
    /// # Errors
    /// Fails when the clipboard cannot take `text`.
    fn clipboard_write_text(&self, text: &str) -> Result<(), PlatformError>;

    /// The primary selection, on the backends that serve one.
    fn primary_selection(&self) -> Option<&dyn PrimarySelection> {
        None
    }

    /// Whether the web overlay pastes by reading the OS clipboard and
    /// injecting the text, rather than by calling `frame.Paste()`.
    /// Pinned per backend, and unrelated to the shell overlay's clipboard.
    fn web_paste_reads_clipboard(&self) -> bool;

    /// # Errors
    /// Fails when the URL cannot be opened.
    fn open_external_url(&self, url: &url::Url) -> Result<(), PlatformError>;

    /// Open a filesystem path in the OS file manager.
    ///
    /// # Errors
    /// Fails when the path cannot be opened.
    fn open_path(&self, path: &Path) -> Result<(), PlatformError>;

    /// Runs `work` to completion without deadlocking work that needs the main
    /// thread. The default awaits it inline.
    fn run_blocking(&self, work: blocking::Work) -> LocalBoxFuture<'_, Result<(), BlockingError>> {
        Box::pin(async move {
            work.await;
            Ok(())
        })
    }

    /// `on_shutdown` runs once per delivered shutdown request. On unix it
    /// runs on `rt`, outside signal context.
    ///
    /// # Errors
    /// Fails when the OS refuses the handler.
    fn install_shutdown_handler(
        &self,
        rt: &tokio::runtime::Handle,
        on_shutdown: Box<dyn Fn() + Send + Sync>,
    ) -> std::io::Result<()> {
        process::install_shutdown(rt, on_shutdown)
    }
}

struct PlatformLeaseWeak {
    platform: &'static dyn Platform,
    live: std::sync::Weak<LeaseState>,
}

enum PlatformPhase {
    Preparing,
    Live(PlatformLeaseWeak),
    Retired,
}

// Publication and revocation share a lock: a callback cannot acquire a new
// dependent after cleanup has checked that the runtime is the sole owner.
#[derive(Clone)]
pub struct LivePlatform(std::sync::Arc<Mutex<PlatformPhase>>);

impl LivePlatform {
    #[must_use]
    pub fn preparing() -> Self {
        Self(std::sync::Arc::new(Mutex::new(PlatformPhase::Preparing)))
    }

    /// Acquire native authority only while the initialized runtime remains live.
    /// A successful lease delays cleanup until its work finishes.
    #[must_use]
    pub fn lease(&self) -> Option<PlatformLease> {
        match &*self.0.lock() {
            PlatformPhase::Live(published) => {
                let live = published.live.upgrade()?;
                live.dependents
                    .send_modify(|dependents| dependents.live += 1);
                Some(PlatformLease {
                    platform: published.platform,
                    live,
                })
            }
            PlatformPhase::Preparing | PlatformPhase::Retired => None,
        }
    }
}

/// Titlebar height, logical pixels.
pub const TITLEBAR_LOGICAL_HEIGHT: c_int = 32;

/// Backend lifecycle authority. Only `PlatformRuntime` can construct this token.
/// Ordinary platform references cannot initialize or destroy the backend.
///
/// ```compile_fail
/// let access = jfn_platform_abi::LifecycleAccess { _private: () };
/// ```
pub struct LifecycleAccess {
    _private: (),
}

#[derive(Debug)]
pub enum PlatformInitError {
    WrongThread,
    Panicked,
    Backend {
        operation: &'static str,
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

impl PlatformInitError {
    pub fn backend(
        operation: &'static str,
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        Self::Backend {
            operation,
            source: source.into(),
        }
    }
}

impl std::fmt::Display for PlatformInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Panicked => f.write_str("platform initialization panicked; rollback required"),
            Self::WrongThread => {
                f.write_str("platform initialization requires the macOS main thread")
            }
            Self::Backend { operation, source } => write!(f, "{operation}: {source}"),
        }
    }
}
impl std::error::Error for PlatformInitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Backend { source, .. } => Some(&**source),
            _ => None,
        }
    }
}

struct Dependents {
    // Live leases, the runtime's own included.
    live: usize,
    abandoned: bool,
}

struct LeaseState {
    dependents: tokio::sync::watch::Sender<Dependents>,
    failures: tokio::sync::mpsc::UnboundedSender<PlatformError>,
}
impl LeaseState {
    async fn dependents_released(&self) -> Result<(), PlatformBusy> {
        let mut dependents = self.dependents.subscribe();
        match dependents
            .wait_for(|dependents| dependents.abandoned || dependents.live == 1)
            .await
        {
            Ok(dependents) if !dependents.abandoned => Ok(()),
            _ => Err(PlatformBusy::Abandoned),
        }
    }
}

/// A dependent keeps the backend alive until its native resources are released.
pub struct PlatformLease {
    platform: &'static dyn Platform,
    live: std::sync::Arc<LeaseState>,
}
impl Clone for PlatformLease {
    fn clone(&self) -> Self {
        self.live
            .dependents
            .send_modify(|dependents| dependents.live += 1);
        Self {
            platform: self.platform,
            live: std::sync::Arc::clone(&self.live),
        }
    }
}
impl Drop for PlatformLease {
    fn drop(&mut self) {
        self.live
            .dependents
            .send_modify(|dependents| dependents.live -= 1);
    }
}
impl PlatformLease {
    /// Native access cannot outlive the lease that keeps its backend alive.
    ///
    /// ```compile_fail
    /// fn escape(lease: &jfn_platform_abi::PlatformLease) -> &'static dyn jfn_platform_abi::Platform {
    ///     lease.platform()
    /// }
    /// ```
    #[must_use]
    pub fn platform(&self) -> &dyn Platform {
        self.platform
    }

    pub fn failed(&self, error: PlatformError) {
        if let Err(unowned) = self.live.failures.send(error) {
            tracing::error!("platform: {}", unowned.0);
            std::process::exit(1);
        }
    }

    pub fn abandon(self) {
        std::mem::ManuallyDrop::new(self)
            .live
            .dependents
            .send_modify(|dependents| dependents.abandoned = true);
    }
}

impl std::ops::Deref for PlatformLease {
    type Target = dyn Platform;
    fn deref(&self) -> &Self::Target {
        self.platform
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PlatformBusy {
    #[error("a platform dependent ended without releasing its lease")]
    Abandoned,
    #[error("platform quiescence: {0}")]
    Quiescence(#[from] BlockingError),
}

/// Thread-confined process owner. Call cleanup after releasing dependent leases.
///
/// macOS construction checks the main thread; elsewhere the application chooses
/// its initialization thread and the non-Send owner keeps teardown on that thread.
/// Dropping without cleanup deliberately retains native state; the application
/// startup owner is responsible for ordered rollback, including during unwinding.
#[must_use = "the initialized platform requires ordered cleanup"]
pub struct PlatformRuntime {
    lease: PlatformLease,
    live: LivePlatform,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}
/// Owns early backend setup, including a host window created before mpv.
///
/// Initialization failure returns this owner so the caller can terminate mpv
/// between backend cleanup and post-window cleanup. No dependency lease exists
/// until initialization succeeds.
#[must_use = "early platform resources require ordered cleanup"]
pub struct PreparedPlatform {
    platform: &'static dyn Platform,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}
impl PreparedPlatform {
    /// # Errors
    /// Fails on macOS when not called on the main thread.
    pub fn claim(platform: Box<dyn Platform>) -> Result<Self, PlatformInitError> {
        #[cfg(target_os = "macos")]
        {
            unsafe extern "C" {
                fn pthread_main_np() -> std::ffi::c_int;
            }
            // SAFETY: this query has no initialization requirements.
            if unsafe { pthread_main_np() } == 0 {
                return Err(PlatformInitError::WrongThread);
            }
        }
        Ok(Self {
            platform: Box::leak(platform),
            _thread: std::marker::PhantomData,
        })
    }

    #[must_use]
    pub fn platform(&self) -> &'static dyn Platform {
        self.platform
    }
    /// # Errors
    /// Fails when backend initialization fails or panics; the error returns
    /// `self` for rollback.
    pub async fn initialize(
        self,
        live: &LivePlatform,
        rt: &tokio::runtime::Handle,
        gpu: std::sync::Arc<jfn_gpu_paint::Surfaces>,
        mpv: *mut c_void,
    ) -> Result<
        (
            PlatformRuntime,
            tokio::sync::mpsc::UnboundedReceiver<PlatformError>,
        ),
        (PlatformInitError, Self),
    > {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::task::Poll;
        let access = LifecycleAccess { _private: () };
        // Catch a backend unwind so `self` is returned for rollback.
        let made = catch_unwind(AssertUnwindSafe(|| {
            self.platform.init(&access, rt, gpu, mpv)
        }));
        let result = match made {
            Ok(mut init) => {
                std::future::poll_fn(|cx| {
                    match catch_unwind(AssertUnwindSafe(|| init.as_mut().poll(cx))) {
                        Ok(Poll::Ready(result)) => Poll::Ready(result),
                        Ok(Poll::Pending) => Poll::Pending,
                        Err(_) => Poll::Ready(Err(PlatformInitError::Panicked)),
                    }
                })
                .await
            }
            Err(_) => Err(PlatformInitError::Panicked),
        };
        if let Err(error) = result {
            return Err((error, self));
        }
        let (failures, failed) = tokio::sync::mpsc::unbounded_channel();
        let lease = PlatformLease {
            platform: self.platform,
            live: std::sync::Arc::new(LeaseState {
                dependents: tokio::sync::watch::Sender::new(Dependents {
                    live: 1,
                    abandoned: false,
                }),
                failures,
            }),
        };
        *live.0.lock() = PlatformPhase::Live(PlatformLeaseWeak {
            platform: self.platform,
            live: std::sync::Arc::downgrade(&lease.live),
        });
        Ok((
            PlatformRuntime {
                lease,
                live: live.clone(),
                _thread: std::marker::PhantomData,
            },
            failed,
        ))
    }
    /// # Errors
    /// Fails when backend detachment, window termination or host release
    /// fails.
    pub async fn cleanup<F, E>(self, terminate_window: F) -> Result<(), PreparedCleanupError<E>>
    where
        F: Future<Output = Result<(), E>>,
    {
        let access = LifecycleAccess { _private: () };
        let detached = self.platform.cleanup(&access).await;
        let rest = PostWindowCleanup {
            platform: self.platform,
            _thread: std::marker::PhantomData,
        }
        .retry(terminate_window)
        .await;
        match detached {
            Ok(()) => rest.map_err(PreparedCleanupError::PostWindow),
            Err(error) => Err(PreparedCleanupError::Detach { error, rest }),
        }
    }
}
impl PlatformRuntime {
    #[must_use]
    pub fn platform(&self) -> &dyn Platform {
        self.lease.platform
    }
    #[must_use]
    pub fn lease(&self) -> PlatformLease {
        self.lease.clone()
    }
    #[must_use]
    pub const fn live(&self) -> &LivePlatform {
        &self.live
    }
    /// ```compile_fail
    /// fn twice(runtime: jfn_platform_abi::PlatformRuntime) {
    ///     let _ = runtime.cleanup(async { Ok::<(), std::convert::Infallible>(()) });
    ///     let _ = runtime.cleanup(async { Ok::<(), std::convert::Infallible>(()) });
    /// }
    /// ```
    ///
    /// `terminate_window` is polled after backend cleanup, which waits until
    /// every dependent released its lease. An abandoned lease returns `Busy` and
    /// leaves it unpolled. No new lease is admitted once cleanup starts.
    ///
    /// # Errors
    /// Fails with `Busy` when a lease was abandoned, or when window
    /// termination or host release fails.
    pub async fn cleanup<F, E>(self, terminate_window: F) -> Result<(), PlatformCleanupError<F, E>>
    where
        F: Future<Output = Result<(), E>>,
    {
        // Retire admission before waiting: native input threads may still be
        // running until backend cleanup, but may no longer start new work.
        *self.live.0.lock() = PlatformPhase::Retired;
        let live = std::sync::Arc::clone(&self.lease.live);
        let released = std::sync::Arc::new(Mutex::new(Err(PlatformBusy::Abandoned)));
        let ended = std::sync::Arc::clone(&released);
        let waited = self
            .platform()
            .run_blocking(Box::pin(async move {
                let outcome = live.dependents_released().await;
                *ended.lock() = outcome;
            }))
            .await;
        let released = match waited {
            Ok(()) => std::mem::replace(&mut *released.lock(), Ok(())),
            Err(error) => Err(error.into()),
        };
        if let Err(reason) = released {
            return Err(PlatformCleanupError::Busy {
                runtime: self,
                terminate: terminate_window,
                reason,
            });
        }
        let access = LifecycleAccess { _private: () };
        let detached = self.platform().cleanup(&access).await;
        let remaining = PostWindowCleanup {
            platform: self.lease.platform,
            _thread: std::marker::PhantomData,
        };
        let rest = remaining.retry(terminate_window).await;
        match detached {
            Ok(()) => rest.map_err(|failure| match failure {
                PostWindowError::Termination { error, post_window } => {
                    PlatformCleanupError::Termination { error, post_window }
                }
                PostWindowError::HostRelease(error) => PlatformCleanupError::HostRelease(error),
            }),
            Err(error) => Err(PlatformCleanupError::Detach { error, rest }),
        }
    }
}

/// Failure retains exactly the phase that can still be retried. A termination
/// failure must never repeat backend detachment or release the host window.
pub enum PlatformCleanupError<F, E> {
    Busy {
        runtime: PlatformRuntime,
        terminate: F,
        reason: PlatformBusy,
    },
    Termination {
        error: E,
        post_window: PostWindowCleanup,
    },
    /// The window is gone and every cleanup phase ran; nothing is retained.
    HostRelease(HostReleaseError),
    Detach {
        error: DetachError,
        rest: Result<(), PostWindowError<E>>,
    },
}

pub enum PreparedCleanupError<E> {
    PostWindow(PostWindowError<E>),
    Detach {
        error: DetachError,
        rest: Result<(), PostWindowError<E>>,
    },
}

pub enum PostWindowError<E> {
    /// Window termination is unconfirmed; the host is retained for a retry.
    Termination {
        error: E,
        post_window: PostWindowCleanup,
    },
    /// The window is gone and post-window cleanup ran, but the backend could
    /// not release something. Nothing is retained.
    HostRelease(HostReleaseError),
}

#[derive(Debug)]
pub struct DetachError {
    operation: &'static str,
    source: Box<dyn std::error::Error + Send + Sync>,
    later: Vec<Self>,
}

impl DetachError {
    pub fn new(
        operation: &'static str,
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        Self {
            operation,
            source: source.into(),
            later: Vec::new(),
        }
    }

    /// A thread joined while detaching.
    ///
    /// # Errors
    /// Fails when the thread panicked.
    pub fn joined(thread: &'static str, joined: std::thread::Result<()>) -> Result<(), Self> {
        joined.map_err(|_panic| Self::new(thread, "thread panicked"))
    }

    /// # Errors
    /// Fails when the thread panicked, or with the error it ended with.
    pub fn finished<E>(
        thread: &'static str,
        joined: std::thread::Result<Result<(), E>>,
    ) -> Result<(), Self>
    where
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        joined.map_or_else(
            |_panic| Err(Self::new(thread, "thread panicked")),
            |ended| ended.map_err(|e| Self::new(thread, e)),
        )
    }

    /// The first failure of `results`, carrying each later one.
    ///
    /// # Errors
    /// Fails with every failure of `results`.
    pub fn first(results: impl IntoIterator<Item = Result<(), Self>>) -> Result<(), Self> {
        let mut failures = results.into_iter().filter_map(Result::err);
        match failures.next() {
            Some(mut first) => {
                first.later.extend(failures);
                Err(first)
            }
            None => Ok(()),
        }
    }
}

impl std::fmt::Display for DetachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.operation, self.source)?;
        for later in &self.later {
            write!(f, "; {later}")?;
        }
        Ok(())
    }
}
impl std::error::Error for DetachError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.source)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AllocError {
    #[error("the platform is not initialized")]
    Uninitialized,
    #[error("the backend could not allocate the surface: {0}")]
    Backend(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl AllocError {
    pub fn backend(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self::Backend(source.into())
    }
}

#[derive(Debug)]
pub struct PlatformError {
    operation: &'static str,
    source: Box<dyn std::error::Error + Send + Sync>,
}

impl PlatformError {
    pub fn new(
        operation: &'static str,
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        Self {
            operation,
            source: source.into(),
        }
    }
}

impl std::fmt::Display for PlatformError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.operation, self.source)
    }
}
impl std::error::Error for PlatformError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.source)
    }
}

/// A backend resource that outlives the window could not be released.
#[derive(Debug)]
pub struct HostReleaseError {
    operation: &'static str,
    source: Box<dyn std::error::Error + Send + Sync>,
}

impl HostReleaseError {
    pub fn new(
        operation: &'static str,
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        Self {
            operation,
            source: source.into(),
        }
    }
}

impl std::fmt::Display for HostReleaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.operation, self.source)
    }
}
impl std::error::Error for HostReleaseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.source)
    }
}

/// Backend detachment completed; the host must remain until window termination
/// is confirmed. Dropping this token deliberately retains native host state.
#[must_use = "post-window resources require confirmed window termination"]
pub struct PostWindowCleanup {
    platform: &'static dyn Platform,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}
impl PostWindowCleanup {
    /// Retry only the remaining termination, without detaching the backend a
    /// second time. Host cleanup runs only on successful termination.
    ///
    /// # Errors
    /// Fails when window termination fails, retaining the host for another
    /// retry, or when host release fails.
    pub async fn retry<E>(
        self,
        terminate_window: impl Future<Output = Result<(), E>>,
    ) -> Result<(), PostWindowError<E>> {
        match terminate_window.await {
            Ok(()) => self.finish().map_err(PostWindowError::HostRelease),
            Err(error) => Err(PostWindowError::Termination {
                error,
                post_window: self,
            }),
        }
    }
    /// The owner calls this only after successfully running retained window
    /// termination work. No other backend cleanup operation is repeated.
    ///
    /// # Errors
    /// Fails when the backend cannot release host state.
    pub fn finish(self) -> Result<(), HostReleaseError> {
        self.platform
            .post_window_cleanup(&LifecycleAccess { _private: () })
    }
    /// Retain the native host until process exit when termination is uncertain.
    pub const fn abandon(self) {}
}
