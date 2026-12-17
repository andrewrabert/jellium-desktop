//! macOS NSApplication lifecycle + window/display-link/menu init.
//!
//! JellyfinApplication NSApplication subclass conforming to CefAppProtocol,
//! the application menu bar (App + Edit), the CADisplayLink target that
//! drives external BeginFrame per browser, and the NSWindow.windowShouldClose:
//! swizzle that routes the WM close button into the app's shutdown.

// Platform entry points take raw pointers from the C/Obj-C boundary; the
// safety contract is the boundary's, matching the wayland/x11 backends.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use parking_lot::Mutex;
use std::cell::Cell;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Weak};

use objc2::ffi::{class_addProtocol, imp_implementationWithBlock};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, AnyProtocol, Bool, Sel};
use objc2::{ClassType, DefinedClass, class, define_class, extern_class, msg_send, sel};
use objc2_app_kit::{
    NSApplicationActivationPolicy, NSApplicationTerminateReply, NSAutoresizingMaskOptions,
    NSEventModifierFlags, NSWindowStyleMask, NSWindowTitleVisibility,
};
use objc2_foundation::{NSObject, NSObjectProtocol, NSRect, NSString};

use crate::compositor::Compositor;
use crate::input::{Cursor, jfn_input_macos_create_view};

use jfn_platform_abi::{DetachError, LogicalSize, PlatformError, PlatformInitError};
use jfn_playback::lifecycle::LifecycleEvent;
use jfn_playback::{CoordinatorHandle, Shutdown};

// Foundation log target for parity with C++ LOG_PLATFORM.
const LOG_TARGET: &str = "Platform";

// =====================================================================
// mpv's window, with the input view, display link and wake observer this
// app attaches to it.
// =====================================================================

/// What one CADisplayLink tick runs.
type FrameDriver = Arc<dyn Fn() + Send + Sync>;

/// mpv's window and everything this app attaches to it, from
/// [`PlayerWindow::attach`] through [`PlayerWindow::detach`].
#[derive(Default)]
pub(crate) struct PlayerWindow {
    attached: Mutex<Attached>,
    /// Shared with the target of the running display link, whose ticks read it.
    frame_driver: Arc<Mutex<Option<FrameDriver>>>,
    /// Registered with the notification centers, which do not retain it. It
    /// refers back to this window weakly.
    wake_observer: Mutex<Option<Retained<JellyfinWakeTarget>>>,
}

#[derive(Default)]
struct Attached {
    /// mpv's `NSWindow`.
    window: Option<Retained<AnyObject>>,
    /// The `JellyfinInputView` over the window's content.
    input_view: Option<Retained<AnyObject>>,
    display_link: Option<DisplayLink>,
}

// SAFETY: retaining and releasing are thread-safe. The objects are attached,
// changed and detached on the main thread; another thread only asks the window
// for its geometry and scale.
unsafe impl Send for Attached {}

/// Where AppKit and CEF callbacks, which can return no error, report one. Each
/// requests the shutdown and is recorded with it.
#[derive(Clone)]
pub(crate) struct CallbackFailures {
    shutdown: Shutdown,
}

impl CallbackFailures {
    pub(crate) const fn new(shutdown: Shutdown) -> Self {
        Self { shutdown }
    }

    pub(crate) fn fail(&self, error: DetachError) {
        self.shutdown
            .fail(PlatformError::new("macOS callback", error));
    }
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
pub(crate) enum WindowError {
    #[error("the window does not exist")]
    NoWindow,
    #[error("the window has no content view")]
    NoContentView,
    #[error("the content view has no layer")]
    NoLayer,
}

impl PlayerWindow {
    /// mpv's `NSWindow`, while it is attached.
    pub(crate) fn ns_window(&self) -> Option<Retained<AnyObject>> {
        self.attached.lock().window.clone()
    }

    /// The `JellyfinInputView`, while it is attached, so a restack can
    /// re-anchor it on top of the overlay views.
    pub(crate) fn input_view(&self) -> Option<Retained<AnyObject>> {
        self.attached.lock().input_view.clone()
    }

    /// Logical content view size in points. Backs `JfnIngest`'s macOS-only
    /// "use the OS's logical size, not osd-dimensions" branch.
    pub(crate) fn logical_content_size(&self) -> Option<LogicalSize> {
        let window = self.ns_window()?;
        unsafe {
            let content_view: *mut AnyObject = msg_send![&*window, contentView];
            if content_view.is_null() {
                return None;
            }
            let bounds: NSRect = msg_send![content_view, bounds];
            let size = LogicalSize {
                w: bounds.size.width as i32,
                h: bounds.size.height as i32,
            };
            (size.w > 0 && size.h > 0).then_some(size)
        }
    }

    /// Runs on the main thread.
    pub(crate) fn apply_theme_color(&self, rgb: u32) -> Result<(), WindowError> {
        let window = self.ns_window().ok_or(WindowError::NoWindow)?;
        unsafe { apply_theme_color_to_window(&window, rgb) }
    }
}

unsafe fn apply_theme_color_to_window(win: &AnyObject, rgb: u32) -> Result<(), WindowError> {
    unsafe {
        let r = ((rgb >> 16) & 0xff) as f64 / 255.0;
        let g = ((rgb >> 8) & 0xff) as f64 / 255.0;
        let b = (rgb & 0xff) as f64 / 255.0;
        let nscolor_cls = class!(NSColor);
        let ns: *mut AnyObject = msg_send![
            nscolor_cls,
            colorWithSRGBRed: r,
            green: g,
            blue: b,
            alpha: 1.0f64
        ];
        let _: () = msg_send![win, setBackgroundColor: ns];
        let cv: *mut AnyObject = msg_send![win, contentView];
        if cv.is_null() {
            return Err(WindowError::NoContentView);
        }
        let layer: *mut AnyObject = msg_send![cv, layer];
        if layer.is_null() {
            return Err(WindowError::NoLayer);
        }
        let cg: *mut c_void = msg_send![ns, CGColor];
        let _: () = msg_send![layer, setBackgroundColor: cg];
    }
    Ok(())
}

// =====================================================================
// JellyfinApplication — NSApplication subclass conforming to
// CefAppProtocol. Stores the BOOL `handlingSendEvent_` in a Cell ivar.
// =====================================================================

#[derive(Default)]
struct JellyfinAppIvars {
    handling_send_event: Cell<bool>,
}

// SAFETY: NSApplication runs on the main thread; instance state is only
// touched from main.
unsafe impl Send for JellyfinAppIvars {}
unsafe impl Sync for JellyfinAppIvars {}

extern_class!(
    #[unsafe(super(NSObject))]
    #[name = "NSApplication"]
    pub struct NSApplication;
);

define_class!(
    #[unsafe(super(NSApplication))]
    #[name = "JellyfinApplication"]
    #[ivars = JellyfinAppIvars]
    struct JellyfinApplication;

    impl JellyfinApplication {
        #[unsafe(method(isHandlingSendEvent))]
        fn is_handling_send_event(&self) -> bool {
            self.ivars().handling_send_event.get()
        }

        #[unsafe(method(setHandlingSendEvent:))]
        fn set_handling_send_event(&self, v: bool) {
            self.ivars().handling_send_event.set(v);
        }

        #[unsafe(method(sendEvent:))]
        unsafe fn send_event(&self, event: *mut AnyObject) {
            self.ivars().handling_send_event.set(true);
            unsafe {
                let _: () = msg_send![super(self), sendEvent: event];
            }
            self.ivars().handling_send_event.set(false);
        }

        #[unsafe(method(handleReopenEvent:withReplyEvent:))]
        unsafe fn handle_reopen(&self, _event: *mut AnyObject, _reply: *mut AnyObject) {
            // Deminiaturize the first miniaturized window.
            unsafe {
                let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
                let windows: *mut AnyObject = msg_send![ns_app, windows];
                if windows.is_null() {
                    return;
                }
                let count: usize = msg_send![windows, count];
                for i in 0..count {
                    let w: *mut AnyObject = msg_send![windows, objectAtIndex: i];
                    if w.is_null() {
                        continue;
                    }
                    let mini: bool = msg_send![w, isMiniaturized];
                    if mini {
                        let _: () = msg_send![w, deminiaturize: ptr::null_mut::<AnyObject>()];
                        break;
                    }
                }
            }
        }
    }
);

/// Attach the `CefAppProtocol` protocol to the `JellyfinApplication` class
/// at runtime. The protocol is declared only in CEF's C++ headers; we look
/// it up by name and add it to the class so
/// `[NSApp conformsToProtocol:@protocol(CefAppProtocol)]` is true.
fn attach_cef_app_protocol(cls: &AnyClass) -> Result<(), PlatformInitError> {
    let Some(proto) = AnyProtocol::get(c"CefAppProtocol") else {
        return Ok(());
    };
    // SAFETY: the class is ours and is not yet registered with AppKit.
    let added = unsafe { class_addProtocol(std::ptr::from_ref(cls).cast_mut(), proto) };
    if added.as_bool() {
        Ok(())
    } else {
        Err(PlatformInitError::backend(
            "CefAppProtocol",
            "the runtime refused the protocol",
        ))
    }
}

// =====================================================================
// JellyfinAppMenuTarget — selects the combined overlay's About tab from the
// native App menu's "About" item.
// =====================================================================

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "JellyfinAppMenuTarget"]
    #[ivars = Arc<dyn Fn() + Send + Sync>]
    pub struct JellyfinAppMenuTarget;

    impl JellyfinAppMenuTarget {
        #[unsafe(method(showAbout:))]
        unsafe fn show_about(&self, _sender: *mut AnyObject) {
            // The installed shell handler retargets the persistent overlay to
            // About without replacing its Settings state.
            (self.ivars())();
        }
    }

    unsafe impl NSObjectProtocol for JellyfinAppMenuTarget {}
);

// =====================================================================
// DisplayLinkTarget — CADisplayLink target that drives external
// BeginFrame on every browser. Fires on the main runloop at the
// display's refresh rate.
// =====================================================================

// =====================================================================
// Lifecycle observer — bridges NSApplication hide/unhide notifications
// and NSWorkspace will-sleep/did-wake notifications into the manager
// FSM (jfn_playback::lifecycle).
// =====================================================================

pub struct LifecycleIvars {
    playback: CoordinatorHandle,
    router: Arc<jfn_input::Router>,
    failures: CallbackFailures,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "JellyfinLifecycleObserver"]
    #[ivars = LifecycleIvars]
    pub struct JellyfinLifecycleObserver;

    impl JellyfinLifecycleObserver {
        /// The app ends by its own shutdown, not by AppKit exiting the process.
        #[unsafe(method(applicationShouldTerminate:))]
        unsafe fn application_should_terminate(
            &self,
            _app: *mut AnyObject,
        ) -> NSApplicationTerminateReply {
            self.ivars().playback.shutdown().request();
            NSApplicationTerminateReply::TerminateCancel
        }

        #[unsafe(method(appDidHide:))]
        unsafe fn app_did_hide(&self, _n: *mut AnyObject) {
            let lifecycle = self.ivars().playback.lifecycle();
            lifecycle.report(LifecycleEvent::Visible(false));
        }
        #[unsafe(method(appDidUnhide:))]
        unsafe fn app_did_unhide(&self, _n: *mut AnyObject) {
            let lifecycle = self.ivars().playback.lifecycle();
            lifecycle.report(LifecycleEvent::Visible(true));
        }
        #[unsafe(method(workspaceWillSleep:))]
        unsafe fn workspace_will_sleep(&self, _n: *mut AnyObject) {
            let lifecycle = self.ivars().playback.lifecycle();
            lifecycle.report(LifecycleEvent::Suspend);
        }
        #[unsafe(method(workspaceDidWake:))]
        unsafe fn workspace_did_wake(&self, _n: *mut AnyObject) {
            let lifecycle = self.ivars().playback.lifecycle();
            lifecycle.report(LifecycleEvent::Resume);
        }
        #[unsafe(method(windowDidBecomeKey:))]
        unsafe fn window_did_become_key(&self, _n: *mut AnyObject) {
            self.ivars().router.keyboard_focus(1);
        }
        #[unsafe(method(windowDidResignKey:))]
        unsafe fn window_did_resign_key(&self, _n: *mut AnyObject) {
            self.ivars().router.keyboard_focus(0);
        }
        /// The window moved to a screen with a different backing scale.
        /// Republishes the extent from the OS state current at this moment;
        /// no mpv property is involved.
        #[unsafe(method(windowDidChangeBackingProperties:))]
        unsafe fn window_did_change_backing_properties(&self, _n: *mut AnyObject) {
            if let Err(e) = self.ivars().playback.rescale_window_extent() {
                self.ivars()
                    .failures
                    .fail(DetachError::new("window extent at the new backing scale", e));
            }
        }
    }

    unsafe impl NSObjectProtocol for JellyfinLifecycleObserver {}
);

unsafe fn install_lifecycle_observer(
    app: *mut AnyObject,
    playback: CoordinatorHandle,
    router: Arc<jfn_input::Router>,
    failures: CallbackFailures,
) -> Retained<JellyfinLifecycleObserver> {
    unsafe {
        let observer: Allocated<JellyfinLifecycleObserver> =
            msg_send![JellyfinLifecycleObserver::class(), alloc];
        let observer = observer.set_ivars(LifecycleIvars {
            playback,
            router,
            failures,
        });
        let observer: Retained<JellyfinLifecycleObserver> = msg_send![super(observer), init];

        let _: () = msg_send![app, setDelegate: &*observer];

        // App-level hide / unhide arrive via the default notification center.
        let nc: *mut AnyObject = msg_send![class!(NSNotificationCenter), defaultCenter];
        for (sel, name) in [
            (sel!(appDidHide:), c"NSApplicationDidHideNotification"),
            (sel!(appDidUnhide:), c"NSApplicationDidUnhideNotification"),
            (
                sel!(windowDidBecomeKey:),
                c"NSWindowDidBecomeKeyNotification",
            ),
            (
                sel!(windowDidResignKey:),
                c"NSWindowDidResignKeyNotification",
            ),
            (
                sel!(windowDidChangeBackingProperties:),
                c"NSWindowDidChangeBackingPropertiesNotification",
            ),
        ] {
            let name_ns: *mut AnyObject =
                msg_send![class!(NSString), stringWithUTF8String: name.as_ptr()];
            let _: () = msg_send![
                nc,
                addObserver: &*observer,
                selector: sel,
                name: name_ns,
                object: std::ptr::null_mut::<AnyObject>(),
            ];
        }

        // System sleep / wake is published by the shared NSWorkspace's own
        // notification center, not the default one.
        let ws: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let ws_nc: *mut AnyObject = msg_send![ws, notificationCenter];
        for (sel, name) in [
            (
                sel!(workspaceWillSleep:),
                c"NSWorkspaceWillSleepNotification",
            ),
            (sel!(workspaceDidWake:), c"NSWorkspaceDidWakeNotification"),
        ] {
            let name_ns: *mut AnyObject =
                msg_send![class!(NSString), stringWithUTF8String: name.as_ptr()];
            let _: () = msg_send![
                ws_nc,
                addObserver: &*observer,
                selector: sel,
                name: name_ns,
                object: std::ptr::null_mut::<AnyObject>(),
            ];
        }

        observer
    }
}

struct DisplayLinkIvars {
    shutdown: Shutdown,
    frame_driver: Arc<Mutex<Option<FrameDriver>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "JellyfinDisplayLinkTarget"]
    #[ivars = DisplayLinkIvars]
    struct JellyfinDisplayLinkTarget;

    impl JellyfinDisplayLinkTarget {
        #[unsafe(method(tick:))]
        unsafe fn tick(&self, _link: *mut AnyObject) {
            if self.ivars().shutdown.is_requested() {
                return;
            }
            let driver = self.ivars().frame_driver.lock().clone();
            if let Some(driver) = driver {
                driver();
            }
        }
    }

    unsafe impl NSObjectProtocol for JellyfinDisplayLinkTarget {}
);

// =====================================================================
// Display link lifecycle.
// =====================================================================

#[derive(Clone, Copy, Debug, thiserror::Error)]
pub(crate) enum DisplayLinkError {
    #[error("the window has no screen")]
    NoScreen,
    #[error("the screen gave no display link")]
    Refused,
}

/// A CADisplayLink on the main run loop. Dropping it ends its ticks, on the
/// main thread.
struct DisplayLink {
    link: Retained<AnyObject>,
    _target: Retained<JellyfinDisplayLinkTarget>,
}

impl Drop for DisplayLink {
    fn drop(&mut self) {
        let _: () = unsafe { msg_send![&*self.link, invalidate] };
    }
}

/// Build a CADisplayLink bound to `window`'s current screen and add it to
/// the main run loop. Its ticks run whatever `frame_driver` then holds.
unsafe fn build_display_link(
    window: &AnyObject,
    shutdown: &Shutdown,
    frame_driver: &Arc<Mutex<Option<FrameDriver>>>,
) -> Result<DisplayLink, DisplayLinkError> {
    unsafe {
        let target: Allocated<JellyfinDisplayLinkTarget> =
            msg_send![JellyfinDisplayLinkTarget::class(), alloc];
        let target = target.set_ivars(DisplayLinkIvars {
            shutdown: shutdown.clone(),
            frame_driver: Arc::clone(frame_driver),
        });
        let target: Retained<JellyfinDisplayLinkTarget> = msg_send![super(target), init];

        let screen: *mut AnyObject = msg_send![window, screen];
        if screen.is_null() {
            return Err(DisplayLinkError::NoScreen);
        }
        let link: Option<Retained<AnyObject>> = msg_send![
            screen,
            displayLinkWithTarget: &*target,
            selector: sel!(tick:),
        ];
        let link = link.ok_or(DisplayLinkError::Refused)?;

        // Force-unpause defensively (NSScreen's factory does NOT document
        // a default state for paused).
        let _: () = msg_send![&*link, setPaused: false];

        // Add to the main run loop in common modes AND default mode (belt
        // and braces — common modes should cover default, but if our
        // NSString constant doesn't match the runtime's @"kCFRunLoopCommonModes"
        // identity, default mode is a guaranteed fallback).
        let main_runloop: *mut AnyObject = msg_send![class!(NSRunLoop), mainRunLoop];
        let common_modes_name = c"kCFRunLoopCommonModes";
        let common_ns: *mut AnyObject = msg_send![
            class!(NSString),
            stringWithUTF8String: common_modes_name.as_ptr()
        ];
        let _: () = msg_send![&*link, addToRunLoop: main_runloop, forMode: common_ns];
        let default_modes_name = c"kCFRunLoopDefaultMode";
        let default_ns: *mut AnyObject = msg_send![
            class!(NSString),
            stringWithUTF8String: default_modes_name.as_ptr()
        ];
        let _: () = msg_send![&*link, addToRunLoop: main_runloop, forMode: default_ns];

        Ok(DisplayLink {
            link,
            _target: target,
        })
    }
}

impl Attached {
    /// Runs on the main thread.
    fn stop_display_link(&mut self) {
        if let Some(link) = self.display_link.take() {
            drop(link);
            tracing::info!(target: LOG_TARGET, "[CVDL] stopped");
        }
    }
}

impl PlayerWindow {
    /// Store the driver before starting CADisplayLink on the main thread.
    pub(crate) fn start_frame_driver(
        &self,
        driver: FrameDriver,
        shutdown: &Shutdown,
    ) -> Result<(), DisplayLinkError> {
        let mut attached = self.attached.lock();
        *self.frame_driver.lock() = Some(driver);
        if attached.display_link.is_some() {
            return Ok(());
        }
        let window = attached.window.as_ref().ok_or(DisplayLinkError::NoScreen)?;
        let link = unsafe { build_display_link(window, shutdown, &self.frame_driver) }?;
        attached.display_link = Some(link);
        tracing::info!(target: LOG_TARGET, "[CVDL] started");
        Ok(())
    }

    /// Stop frame production and release its callback on the main thread.
    pub(crate) fn stop_frame_driver(&self) {
        let mut attached = self.attached.lock();
        attached.stop_display_link();
        drop(self.frame_driver.lock().take());
    }

    /// Rebuild the display link against the window's current screen, unless
    /// shutdown has begun or no window exists. The
    /// CADisplayLink returned by `-[NSScreen displayLinkWithTarget:selector:]`
    /// is bound to one specific display; after display sleep or a screen
    /// reconfiguration that display goes away under it and the link stops
    /// ticking, so external BeginFrame stalls and CEF paints nothing new — the
    /// UI looks frozen and unresponsive. Build the replacement first, and only
    /// swap + invalidate the old link if the new one came up.
    fn restart_display_link(&self, shutdown: &Shutdown) -> Result<(), DisplayLinkError> {
        if shutdown.is_requested() {
            return Ok(());
        }
        let mut attached = self.attached.lock();
        let Some(window) = attached.window.as_ref() else {
            return Ok(());
        };
        let link = unsafe { build_display_link(window, shutdown, &self.frame_driver) }?;
        drop(attached.display_link.replace(link));
        tracing::info!(target: LOG_TARGET, "[CVDL] restarted");
        Ok(())
    }
}

// =====================================================================
// JellyfinWakeTarget — observer for NSWorkspaceDidWakeNotification and
// NSApplicationDidChangeScreenParametersNotification. Both leave the
// screen-bound CADisplayLink stale (the display it was attached to slept
// or was reconfigured); restarting the link against the window's current
// screen resumes BeginFrame and restores a responsive UI.
// =====================================================================

struct WakeIvars {
    window: Weak<PlayerWindow>,
    failures: CallbackFailures,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "JellyfinWakeTarget"]
    #[ivars = WakeIvars]
    struct JellyfinWakeTarget;

    impl JellyfinWakeTarget {
        #[unsafe(method(displayLinkNeedsRestart:))]
        unsafe fn display_link_needs_restart(&self, _note: *mut AnyObject) {
            tracing::info!(
                target: LOG_TARGET,
                "[WAKE] wake/screen-change; restarting display link"
            );
            let WakeIvars { window, failures } = self.ivars();
            if let Some(window) = window.upgrade()
                && let Err(error) = window.restart_display_link(&failures.shutdown)
            {
                failures.fail(DetachError::new("CADisplayLink restart", error));
            }
        }
    }

    unsafe impl NSObjectProtocol for JellyfinWakeTarget {}
);

/// Subscribe to the system wake and screen-reconfiguration notifications
/// that strand the CADisplayLink on a defunct display. The notification centers
/// do not retain the observer; the caller keeps it.
unsafe fn start_wake_observer(
    window: Weak<PlayerWindow>,
    failures: CallbackFailures,
) -> Retained<JellyfinWakeTarget> {
    unsafe {
        let target: Allocated<JellyfinWakeTarget> = msg_send![JellyfinWakeTarget::class(), alloc];
        let target = target.set_ivars(WakeIvars { window, failures });
        let target: Retained<JellyfinWakeTarget> = msg_send![super(target), init];

        let sel_restart = sel!(displayLinkNeedsRestart:);

        // Wake notifications post on NSWorkspace's own notification center.
        // System sleep (Apple menu, lid, full idle sleep) posts DidWake;
        // display-only sleep (screen off, machine awake) posts
        // ScreensDidWake instead. Either can strand the link, so observe
        // both — restarting is idempotent.
        let ws: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let ws_nc: *mut AnyObject = msg_send![ws, notificationCenter];
        for name in [
            c"NSWorkspaceDidWakeNotification",
            c"NSWorkspaceScreensDidWakeNotification",
        ] {
            let name_ns: *mut AnyObject =
                msg_send![class!(NSString), stringWithUTF8String: name.as_ptr()];
            let _: () = msg_send![
                ws_nc,
                addObserver: &*target,
                selector: sel_restart,
                name: name_ns,
                object: ptr::null_mut::<AnyObject>(),
            ];
        }

        // Screen reconfiguration (display added/removed/rearranged) posts
        // on the default center.
        let nc: *mut AnyObject = msg_send![class!(NSNotificationCenter), defaultCenter];
        let screen_name: *mut AnyObject = msg_send![
            class!(NSString),
            stringWithUTF8String: c"NSApplicationDidChangeScreenParametersNotification".as_ptr()
        ];
        let _: () = msg_send![
            nc,
            addObserver: &*target,
            selector: sel_restart,
            name: screen_name,
            object: ptr::null_mut::<AnyObject>(),
        ];

        tracing::info!(
            target: LOG_TARGET,
            "[WAKE] subscribed to wake + screen-change notifications"
        );
        target
    }
}

// =====================================================================
// PlayerWindow::attach — locates mpv's NSWindow, swizzles
// windowShouldClose:, installs the input view, sets up titlebar/theme.
// =====================================================================

unsafe fn visible_window() -> Option<Retained<AnyObject>> {
    unsafe {
        let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let windows: *mut AnyObject = msg_send![ns_app, windows];
        if windows.is_null() {
            return None;
        }
        let count: usize = msg_send![windows, count];
        for i in 0..count {
            let w: *mut AnyObject = msg_send![windows, objectAtIndex: i];
            if w.is_null() {
                continue;
            }
            let visible: bool = msg_send![w, isVisible];
            if visible {
                // Retain — the returned NSArray entry is owned by
                // the array; we promote to a strong ref.
                return Retained::retain(w);
            }
        }
        None
    }
}

impl PlayerWindow {
    pub(crate) fn attach(
        self: &Arc<Self>,
        playback: &CoordinatorHandle,
        router: Arc<jfn_input::Router>,
        cursor: Arc<Mutex<Cursor>>,
        failures: &CallbackFailures,
    ) -> Result<(), PlatformInitError> {
        tracing::info!(target: LOG_TARGET, "[INIT] macos_init: waiting for mpv window");

        unsafe {
            // Block the main run loop until mpv creates its NSWindow. mpv's
            // window-creation work runs as a dispatch on the main queue, which
            // fires a run-loop source. Each iteration drains pending events,
            // checks, then blocks until *some* source fires (typically the
            // window dispatch).
            let window = loop {
                crate::backend::macos_pump();
                if let Some(window) = visible_window() {
                    break window;
                }
                if playback.shutdown().is_requested() {
                    return Err(PlatformInitError::backend(
                        "macOS window acquisition",
                        "shutdown was requested before mpv created a visible window",
                    ));
                }
                crate::backend::macos_wait_for_source();
            };
            let mut guard = self.attached.lock();
            let attached = &mut *guard;
            let window: &AnyObject = attached.window.insert(window);
            tracing::info!(
                target: LOG_TARGET,
                "[INIT] macos_init: got window={:?}",
                ptr::from_ref(window)
            );

            // Swizzle windowShouldClose: on the actual window class — mpv's
            // implementation routes through MP_KEY_CLOSE_WIN which we
            // disable. Replace with a block that requests the shutdown and
            // returns NO (the shutdown closes the window, not AppKit).
            let cls: *const AnyClass = msg_send![window, class];
            let method = cls
                .as_ref()
                .and_then(|c| c.instance_method(sel!(windowShouldClose:)))
                .ok_or_else(|| {
                    PlatformInitError::backend(
                        "macOS window close button",
                        "the window class has no windowShouldClose:",
                    )
                })?;
            // The block signature for the swizzled method is
            //   BOOL block(id self, NSWindow* win).
            let shutdown = playback.shutdown().clone();
            let close = block2::RcBlock::new(
                move |_window: *mut AnyObject, _sender: *mut AnyObject| -> Bool {
                    shutdown.request();
                    Bool::NO
                },
            );
            // The runtime copies the block, so it outlives `close`.
            let imp =
                imp_implementationWithBlock(block2::RcBlock::as_ptr(&close).cast::<AnyObject>());
            let _ = method.set_implementation(imp);

            // Clear --force-window-position so subsequent reconfigs don't
            // re-snap the window back to the saved boot position.
            playback
                .player()
                .mpv()
                .and_then(|mpv| mpv.set_force_window_position(false))
                .map_err(|e| PlatformInitError::backend("mpv force-window-position", e))?;

            // Dock icon.
            let no_icon = |reason| PlatformInitError::backend("macOS dock icon", reason);
            let bundle: *mut AnyObject = msg_send![class!(NSBundle), mainBundle];
            if bundle.is_null() {
                return Err(no_icon("the app has no bundle"));
            }
            let res_path: *mut AnyObject = msg_send![bundle, resourcePath];
            if res_path.is_null() {
                return Err(no_icon("the bundle has no resource directory"));
            }
            let icon_name = NSString::from_str("AppIcon.icns");
            let icon_path: *mut AnyObject =
                msg_send![res_path, stringByAppendingPathComponent: &*icon_name];
            let icon: *mut AnyObject = msg_send![class!(NSImage), alloc];
            let icon: *mut AnyObject = msg_send![icon, initWithContentsOfFile: icon_path];
            if icon.is_null() {
                return Err(no_icon("AppIcon.icns is not a readable image"));
            }
            let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let _: () = msg_send![ns_app, setApplicationIconImage: icon];
            let _: () = msg_send![icon, release];

            // Transparent titlebar.
            let _: () = msg_send![window, setTitlebarAppearsTransparent: true];
            let _: () = msg_send![window, setTitleVisibility: NSWindowTitleVisibility::Hidden];
            let mask: NSWindowStyleMask = msg_send![window, styleMask];
            let _: () = msg_send![
                window,
                setStyleMask: mask | NSWindowStyleMask::FullSizeContentView
            ];

            let content_view: *mut AnyObject = msg_send![window, contentView];
            if content_view.is_null() {
                return Err(PlatformInitError::backend(
                    "macOS window",
                    WindowError::NoContentView,
                ));
            }
            let layer: *mut AnyObject = msg_send![content_view, layer];
            if layer.is_null() {
                let _: () = msg_send![content_view, setWantsLayer: true];
            }

            // Cover AppKit fill before CEF delivers its first frame.
            const K_BG_COLOR: u32 = 0x101010;
            // Apply directly — we're on the main thread here, and
            // `apply_theme_color` would take the lock already held.
            apply_theme_color_to_window(window, K_BG_COLOR)
                .map_err(|error| PlatformInitError::backend("macOS window background", error))?;

            let input_view = jfn_input_macos_create_view(router, cursor, failures.clone())
                .ok_or_else(|| {
                    PlatformInitError::backend("macOS input view", "AppKit created no view")
                })?;
            let input_view: &AnyObject = attached.input_view.insert(input_view);
            let bounds: NSRect = msg_send![content_view, bounds];
            let _: () = msg_send![input_view, setFrame: bounds];
            let _: () = msg_send![
                input_view,
                setAutoresizingMask: NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable
            ];
            let _: () = msg_send![content_view, addSubview: input_view];

            let _: () = msg_send![window, setAcceptsMouseMovedEvents: true];
            let focused: bool = msg_send![window, makeFirstResponder: input_view];
            if !focused {
                return Err(PlatformInitError::backend(
                    "macOS input view",
                    "the window refused it as first responder",
                ));
            }

            // Restart the link on wake / screen reconfiguration — otherwise it
            // stays bound to a display that slept and stops ticking. The link
            // itself is added to the run loop by `start_frame_driver`, once there
            // is a driver for its ticks to reach.
            *self.wake_observer.lock() =
                Some(start_wake_observer(Arc::downgrade(self), failures.clone()));

            tracing::info!(
                target: LOG_TARGET,
                "[INIT] Metal compositor initialized input_view={:?}",
                ptr::from_ref(input_view)
            );
            Ok(())
        }
    }

    /// Stop the display link, remove the input view, tear down the compositor
    /// and let go of mpv's window, in that order. Runs on the main thread.
    pub(crate) fn detach(&self, compositor: &Compositor) {
        let mut attached = self.attached.lock();
        attached.stop_display_link();
        if let Some(input_view) = attached.input_view.take() {
            let _: () = unsafe { msg_send![&*input_view, removeFromSuperview] };
        }
        compositor.cleanup();
        attached.window = None;
    }
}

// =====================================================================
// macos_early_init — install JellyfinApplication as the NSApp instance,
// set the activation policy, build the App + Edit menu bar.
// =====================================================================

/// The targets AppKit's application object calls without retaining them: the
/// About menu item's and the application delegate. Kept for the process
/// lifetime by the platform.
pub(crate) struct ApplicationTargets {
    _about: Retained<JellyfinAppMenuTarget>,
    _lifecycle: Retained<JellyfinLifecycleObserver>,
}

/// `None` in a CEF subprocess, which has no menu and follows no lifecycle.
pub(crate) fn macos_early_init(
    playback: &CoordinatorHandle,
    router: &Arc<jfn_input::Router>,
    open_about: &Arc<dyn Fn() + Send + Sync>,
    failures: &CallbackFailures,
) -> Result<Option<ApplicationTargets>, PlatformInitError> {
    unsafe {
        // Attach CefAppProtocol to our subclass before -sharedApplication
        // is called so CEF's runtime conforms-to check passes.
        attach_cef_app_protocol(JellyfinApplication::class())?;

        let app_obj: *mut AnyObject = msg_send![JellyfinApplication::class(), sharedApplication];

        // Install Apple-event reopen handler (Dock click etc.).
        let ae_mgr: *mut AnyObject =
            msg_send![class!(NSAppleEventManager), sharedAppleEventManager];
        // kCoreEventClass = 'aevt', kAEReopenApplication = 'rapp'.
        const K_CORE_EVENT_CLASS: u32 = 0x61_65_76_74; // 'aevt'
        const K_AE_REOPEN_APPLICATION: u32 = 0x72_61_70_70; // 'rapp'
        let sel = sel!(handleReopenEvent:withReplyEvent:);
        let _: () = msg_send![
            ae_mgr,
            setEventHandler: app_obj,
            andSelector: sel,
            forEventClass: K_CORE_EVENT_CLASS,
            andEventID: K_AE_REOPEN_APPLICATION,
        ];

        // Subprocesses (GPU, renderer): hide from Dock and skip menu setup.
        let subproc = std::env::var_os("JELLYFIN_CEF_SUBPROCESS").is_some();
        if subproc {
            set_activation_policy(app_obj, NSApplicationActivationPolicy::Prohibited)?;
            return Ok(None);
        }

        set_activation_policy(app_obj, NSApplicationActivationPolicy::Regular)?;

        // Disable AppKit's automatic Edit-menu inserts (Dictation,
        // Character Palette) so a plain "e" can't trigger them.
        let defaults: *mut AnyObject = msg_send![class!(NSUserDefaults), standardUserDefaults];
        for k in [
            c"NSDisabledDictationMenuItem",
            c"NSDisabledCharacterPaletteMenuItem",
        ] {
            let ns: *mut AnyObject = msg_send![class!(NSString), stringWithUTF8String: k.as_ptr()];
            let _: () = msg_send![defaults, setBool: true, forKey: ns];
        }

        let mt: Allocated<JellyfinAppMenuTarget> = msg_send![JellyfinAppMenuTarget::class(), alloc];
        let mt = mt.set_ivars(Arc::clone(open_about));
        let mt: Retained<JellyfinAppMenuTarget> = msg_send![super(mt), init];

        // Subscribe to NSApplication hide/unhide and NSWorkspace sleep/wake
        // so the manager FSM can drive CEF visibility on lifecycle changes.
        let lifecycle = install_lifecycle_observer(
            app_obj,
            playback.clone(),
            Arc::clone(router),
            failures.clone(),
        );

        // Build the menu bar.
        let menubar: *mut AnyObject = msg_send![class!(NSMenu), alloc];
        let menubar: *mut AnyObject = msg_send![menubar, init];

        // -- App menu ----------------------------------------------------
        let app_item: *mut AnyObject = msg_send![class!(NSMenuItem), alloc];
        let app_item: *mut AnyObject = msg_send![app_item, init];
        let _: () = msg_send![menubar, addItem: app_item];

        let app_menu: *mut AnyObject = msg_send![class!(NSMenu), alloc];
        let app_menu: *mut AnyObject = msg_send![app_menu, init];

        add_menu_item(
            app_menu,
            "About Jellium Desktop",
            sel!(showAbout:),
            "",
            Some(&mt),
            NSEventModifierFlags::empty(),
        );
        add_separator(app_menu);
        add_menu_item(
            app_menu,
            "Hide Jellium Desktop",
            sel!(hide:),
            "h",
            None,
            NSEventModifierFlags::empty(),
        );
        let opt_cmd_mask = NSEventModifierFlags::Option | NSEventModifierFlags::Command;
        add_menu_item(
            app_menu,
            "Hide Others",
            sel!(hideOtherApplications:),
            "h",
            None,
            opt_cmd_mask,
        );
        add_menu_item(
            app_menu,
            "Show All",
            sel!(unhideAllApplications:),
            "",
            None,
            NSEventModifierFlags::empty(),
        );
        add_separator(app_menu);
        add_menu_item(
            app_menu,
            "Quit",
            sel!(terminate:),
            "q",
            None,
            NSEventModifierFlags::empty(),
        );

        let _: () = msg_send![app_item, setSubmenu: app_menu];
        let _: () = msg_send![app_menu, release];
        let _: () = msg_send![app_item, release];

        // -- Edit menu ---------------------------------------------------
        let edit_item: *mut AnyObject = msg_send![class!(NSMenuItem), alloc];
        let edit_item: *mut AnyObject = msg_send![edit_item, init];
        let _: () = msg_send![menubar, addItem: edit_item];

        let edit_menu: *mut AnyObject = msg_send![class!(NSMenu), alloc];
        let title_ns: *mut AnyObject =
            msg_send![class!(NSString), stringWithUTF8String: c"Edit".as_ptr()];
        let edit_menu: *mut AnyObject = msg_send![edit_menu, initWithTitle: title_ns];

        add_menu_item(
            edit_menu,
            "Undo",
            sel!(undo:),
            "z",
            None,
            NSEventModifierFlags::empty(),
        );
        add_menu_item(
            edit_menu,
            "Redo",
            sel!(redo:),
            "Z",
            None,
            NSEventModifierFlags::empty(),
        );
        add_separator(edit_menu);
        add_menu_item(
            edit_menu,
            "Cut",
            sel!(cut:),
            "x",
            None,
            NSEventModifierFlags::empty(),
        );
        add_menu_item(
            edit_menu,
            "Copy",
            sel!(copy:),
            "c",
            None,
            NSEventModifierFlags::empty(),
        );
        add_menu_item(
            edit_menu,
            "Paste",
            sel!(paste:),
            "v",
            None,
            NSEventModifierFlags::empty(),
        );
        add_separator(edit_menu);
        add_menu_item(
            edit_menu,
            "Select All",
            sel!(selectAll:),
            "a",
            None,
            NSEventModifierFlags::empty(),
        );

        let _: () = msg_send![edit_item, setSubmenu: edit_menu];
        let _: () = msg_send![edit_menu, release];
        let _: () = msg_send![edit_item, release];

        let _: () = msg_send![app_obj, setMainMenu: menubar];
        let _: () = msg_send![menubar, release];

        let _: () = msg_send![app_obj, activateIgnoringOtherApps: true];

        Ok(Some(ApplicationTargets {
            _about: mt,
            _lifecycle: lifecycle,
        }))
    }
}

unsafe fn set_activation_policy(
    app: *mut AnyObject,
    policy: NSApplicationActivationPolicy,
) -> Result<(), PlatformInitError> {
    let accepted: bool = unsafe { msg_send![app, setActivationPolicy: policy] };
    if accepted {
        Ok(())
    } else {
        Err(PlatformInitError::backend(
            "macOS activation policy",
            "AppKit refused it",
        ))
    }
}

unsafe fn add_separator(menu: *mut AnyObject) {
    unsafe {
        let sep: *mut AnyObject = msg_send![class!(NSMenuItem), separatorItem];
        let _: () = msg_send![menu, addItem: sep];
    }
}

unsafe fn add_menu_item(
    menu: *mut AnyObject,
    title: &str,
    action: Sel,
    key_equiv: &str,
    target: Option<&AnyObject>,
    modifier_mask: NSEventModifierFlags,
) {
    unsafe {
        let title_ns = NSString::from_str(title);
        let ke_ns = NSString::from_str(key_equiv);
        let item: *mut AnyObject = msg_send![class!(NSMenuItem), alloc];
        let item: *mut AnyObject = msg_send![
            item,
            initWithTitle: &*title_ns,
            action: action,
            keyEquivalent: &*ke_ns,
        ];
        if let Some(t) = target {
            let _: () = msg_send![item, setTarget: t];
        }
        if !modifier_mask.is_empty() {
            let _: () = msg_send![item, setKeyEquivalentModifierMask: modifier_mask];
        }
        let _: () = msg_send![menu, addItem: item];
        let _: () = msg_send![item, release];
    }
}
