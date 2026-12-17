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
use std::sync::Arc;

use objc2::ffi::{class_addProtocol, imp_implementationWithBlock};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, AnyProtocol, Bool, Sel};
use objc2::{ClassType, DefinedClass, class, define_class, extern_class, msg_send, sel};
use objc2_app_kit::{
    NSApplicationActivationPolicy, NSApplicationTerminateReply, NSAutoresizingMaskOptions,
    NSEventModifierFlags, NSWindowStyleMask, NSWindowTitleVisibility,
};
use objc2_foundation::{NSObject, NSObjectProtocol, NSRect, NSString};

// The input NSView is created by the input module; we adopt the
// +1-retained NSView returned here; ownership moves into INPUT_VIEW.
use crate::input::{Cursor, jfn_input_macos_create_view};

use jfn_platform_abi::{DetachError, LogicalSize, PlatformInitError};
use jfn_playback::lifecycle::LifecycleEvent;
use jfn_playback::{CoordinatorHandle, Shutdown};

// Foundation log target for parity with C++ LOG_PLATFORM.
const LOG_TARGET: &str = "Platform";

// =====================================================================
// Global window + input view + display link state.
// =====================================================================

struct InitState {
    /// `NSWindow*` (mpv's VO window). Retained NS object pointer; we keep
    /// it as a raw pointer so the Mutex stays `Send`. Lifetime: from
    /// macos_init through macos_cleanup.
    window: *mut AnyObject,
    /// `JellyfinInputView*` (NSView subclass owned by Rust input crate).
    /// `jfn_input_macos_create_view` returns a +1-retained ref; we hold
    /// it here until cleanup releases.
    input_view: *mut AnyObject,
    /// `DisplayLinkTarget*` retained instance.
    display_link_target: *mut AnyObject,
    /// `CADisplayLink*` retained instance.
    display_link: *mut AnyObject,
    /// `JellyfinAppMenuTarget*` retained for process lifetime.
    app_menu_target: *mut AnyObject,
    /// `JellyfinWakeTarget*` retained for process lifetime — the
    /// NSWorkspace/screen-change observer that restarts the display link.
    wake_target: *mut AnyObject,
    /// `JellyfinLifecycleObserver*` retained for process lifetime —
    /// receives NSApplication hide/unhide + NSWorkspace sleep/wake.
    lifecycle_observer: *mut AnyObject,
    /// What a CADisplayLink tick drives. Stored by
    /// `CefHost::start_frame_driver`, which starts the link in the same call,
    /// so no tick runs before it is here.
    frame_driver: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

unsafe impl Send for InitState {}

static INIT_STATE: Mutex<InitState> = Mutex::new(InitState {
    window: ptr::null_mut(),
    input_view: ptr::null_mut(),
    display_link_target: ptr::null_mut(),
    display_link: ptr::null_mut(),
    app_menu_target: ptr::null_mut(),
    wake_target: ptr::null_mut(),
    lifecycle_observer: ptr::null_mut(),
    frame_driver: None,
});

/// Where AppKit and CEF callbacks, which can return no error, report one. The
/// first requests the shutdown and is what the cleanup returns.
#[derive(Clone)]
pub(crate) struct CallbackFailures {
    first: Arc<Mutex<Result<(), DetachError>>>,
    shutdown: Shutdown,
}

impl CallbackFailures {
    pub(crate) fn new(shutdown: Shutdown) -> Self {
        Self {
            first: Arc::new(Mutex::new(Ok(()))),
            shutdown,
        }
    }

    pub(crate) fn fail(&self, error: DetachError) {
        {
            let mut first = self.first.lock();
            if first.is_ok() {
                *first = Err(error);
            }
        }
        self.shutdown.request();
    }

    fn take(&self) -> Result<(), DetachError> {
        std::mem::replace(&mut *self.first.lock(), Ok(()))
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

/// Returns the `NSWindow*` (non-retaining) for use by other modules.
/// Null before macos_init or after macos_cleanup.
pub fn jfn_macos_get_window() -> *mut AnyObject {
    INIT_STATE.lock().window
}

/// Returns the `JellyfinInputView*` (non-retaining) so `macos_apply_stack`
/// can re-anchor it on top of the CefLayer subviews after a reorder.
pub fn jfn_macos_get_input_view() -> *mut AnyObject {
    INIT_STATE.lock().input_view
}

/// Logical content view size in points. Backs `JfnIngest`'s macOS-only
/// "use the OS's logical size, not osd-dimensions" branch.
pub(crate) fn logical_content_size() -> Option<LogicalSize> {
    unsafe {
        let win = INIT_STATE.lock().window;
        if win.is_null() {
            return None;
        }
        let content_view: *mut AnyObject = msg_send![win, contentView];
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

pub(crate) fn jfn_macos_apply_theme_color_on_main(rgb: u32) -> Result<(), WindowError> {
    let win = INIT_STATE.lock().window;
    unsafe { apply_theme_color_to_window(win, rgb) }
}

/// Lock-free body. Callers that already hold `INIT_STATE` must use this
/// directly with the window they own — re-entering `INIT_STATE` self-deadlocks.
unsafe fn apply_theme_color_to_window(win: *mut AnyObject, rgb: u32) -> Result<(), WindowError> {
    if win.is_null() {
        return Err(WindowError::NoWindow);
    }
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
) {
    unsafe {
        let observer: Allocated<JellyfinLifecycleObserver> =
            msg_send![JellyfinLifecycleObserver::class(), alloc];
        let observer = observer.set_ivars(LifecycleIvars {
            playback,
            router,
            failures,
        });
        let observer: Retained<JellyfinLifecycleObserver> = msg_send![super(observer), init];
        let observer_obj: *mut AnyObject = Retained::into_raw(observer) as *mut AnyObject;

        let _: () = msg_send![app, setDelegate: observer_obj];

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
                addObserver: observer_obj,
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
                addObserver: observer_obj,
                selector: sel,
                name: name_ns,
                object: std::ptr::null_mut::<AnyObject>(),
            ];
        }

        INIT_STATE.lock().lifecycle_observer = observer_obj;
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "JellyfinDisplayLinkTarget"]
    #[ivars = Shutdown]
    pub struct JellyfinDisplayLinkTarget;

    impl JellyfinDisplayLinkTarget {
        #[unsafe(method(tick:))]
        unsafe fn tick(&self, _link: *mut AnyObject) {
            if self.ivars().is_requested() {
                return;
            }
            let driver = INIT_STATE.lock().frame_driver.clone();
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

/// Build a CADisplayLink bound to `window`'s current screen and add it to
/// the main run loop. Returns `(target, link)` (both +1-retained).
/// Does NOT touch `InitState` — callers decide how to install the result,
/// which lets `restart_display_link` build the replacement before tearing
/// down the old one.
unsafe fn build_display_link(
    window: *mut AnyObject,
    shutdown: &Shutdown,
) -> Result<(*mut AnyObject, *mut AnyObject), DisplayLinkError> {
    unsafe {
        let target: Allocated<JellyfinDisplayLinkTarget> =
            msg_send![JellyfinDisplayLinkTarget::class(), alloc];
        let target = target.set_ivars(shutdown.clone());
        let target: Retained<JellyfinDisplayLinkTarget> = msg_send![super(target), init];
        let target_obj: *mut AnyObject = Retained::into_raw(target) as *mut AnyObject;

        let screen: *mut AnyObject = msg_send![window, screen];
        if screen.is_null() {
            let _: () = msg_send![target_obj, release];
            return Err(DisplayLinkError::NoScreen);
        }
        let sel_tick = sel!(tick:);
        let link: *mut AnyObject = msg_send![
            screen,
            displayLinkWithTarget: target_obj,
            selector: sel_tick,
        ];
        if link.is_null() {
            let _: () = msg_send![target_obj, release];
            return Err(DisplayLinkError::Refused);
        }
        // Retain — the result of `-displayLinkWithTarget:selector:` is
        // autoreleased.
        let _: () = msg_send![link, retain];

        // Force-unpause defensively (NSScreen's factory does NOT document
        // a default state for paused).
        let _: () = msg_send![link, setPaused: false];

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
        let _: () = msg_send![link, addToRunLoop: main_runloop, forMode: common_ns];
        let default_modes_name = c"kCFRunLoopDefaultMode";
        let default_ns: *mut AnyObject = msg_send![
            class!(NSString),
            stringWithUTF8String: default_modes_name.as_ptr()
        ];
        let _: () = msg_send![link, addToRunLoop: main_runloop, forMode: default_ns];

        Ok((target_obj, link))
    }
}

unsafe fn start_display_link(
    state: &mut InitState,
    shutdown: &Shutdown,
) -> Result<(), DisplayLinkError> {
    let (target_obj, link) = unsafe { build_display_link(state.window, shutdown) }?;
    state.display_link_target = target_obj;
    state.display_link = link;
    tracing::info!(target: LOG_TARGET, "[CVDL] started");
    Ok(())
}

/// Rebuild the display link against the window's current screen. The
/// CADisplayLink returned by `-[NSScreen displayLinkWithTarget:selector:]`
/// is bound to one specific display; after display sleep or a screen
/// reconfiguration that display goes away under it and the link stops
/// ticking, so external BeginFrame stalls and CEF paints nothing new — the
/// UI looks frozen and unresponsive. Build the replacement first, and only
/// swap + invalidate the old link if the new one came up.
unsafe fn restart_display_link(
    state: &mut InitState,
    shutdown: &Shutdown,
) -> Result<(), DisplayLinkError> {
    unsafe {
        let (target_obj, link) = build_display_link(state.window, shutdown)?;
        let old_target = state.display_link_target;
        let old_link = state.display_link;
        state.display_link_target = target_obj;
        state.display_link = link;
        if !old_link.is_null() {
            let _: () = msg_send![old_link, invalidate];
            let _: () = msg_send![old_link, release];
        }
        if !old_target.is_null() {
            let _: () = msg_send![old_target, release];
        }
        tracing::info!(target: LOG_TARGET, "[CVDL] restarted");
    }
    Ok(())
}

unsafe fn stop_display_link(state: &mut InitState) {
    unsafe {
        if state.display_link.is_null() {
            return;
        }
        let _: () = msg_send![state.display_link, invalidate];
        let _: () = msg_send![state.display_link, release];
        state.display_link = ptr::null_mut();
        if !state.display_link_target.is_null() {
            let _: () = msg_send![state.display_link_target, release];
            state.display_link_target = ptr::null_mut();
        }
        tracing::info!(target: LOG_TARGET, "[CVDL] stopped");
    }
}

/// Stop frame production and release its callback on the main thread.
pub fn stop_frame_driver() {
    let mut state = INIT_STATE.lock();
    // SAFETY: display-link operations are called on the application's main thread.
    unsafe {
        stop_display_link(&mut state);
    }
    state.frame_driver.take();
}

/// Store the driver before starting CADisplayLink on the main thread.
pub(crate) fn start_frame_driver(
    driver: std::sync::Arc<dyn Fn() + Send + Sync>,
    shutdown: &Shutdown,
) -> Result<(), DisplayLinkError> {
    let mut state = INIT_STATE.lock();
    state.frame_driver = Some(driver);
    if !state.display_link.is_null() {
        return Ok(());
    }
    unsafe { start_display_link(&mut state, shutdown) }
}

/// Rebuild the link unless shutdown has begun or no window exists.
fn restart_display_link_locked(failures: &CallbackFailures) {
    if failures.shutdown.is_requested() {
        return;
    }
    let mut state = INIT_STATE.lock();
    if state.window.is_null() {
        return;
    }
    let restarted = unsafe { restart_display_link(&mut state, &failures.shutdown) };
    drop(state);
    if let Err(error) = restarted {
        failures.fail(DetachError::new("CADisplayLink restart", error));
    }
}

// =====================================================================
// JellyfinWakeTarget — observer for NSWorkspaceDidWakeNotification and
// NSApplicationDidChangeScreenParametersNotification. Both leave the
// screen-bound CADisplayLink stale (the display it was attached to slept
// or was reconfigured); restarting the link against the window's current
// screen resumes BeginFrame and restores a responsive UI.
// =====================================================================

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "JellyfinWakeTarget"]
    #[ivars = CallbackFailures]
    struct JellyfinWakeTarget;

    impl JellyfinWakeTarget {
        #[unsafe(method(displayLinkNeedsRestart:))]
        unsafe fn display_link_needs_restart(&self, _note: *mut AnyObject) {
            tracing::info!(
                target: LOG_TARGET,
                "[WAKE] wake/screen-change; restarting display link"
            );
            restart_display_link_locked(self.ivars());
        }
    }

    unsafe impl NSObjectProtocol for JellyfinWakeTarget {}
);

/// Subscribe to the system wake and screen-reconfiguration notifications
/// that strand the CADisplayLink on a defunct display. Installed once from
/// `macos_init`; the target is retained for the process lifetime.
unsafe fn start_wake_observer(state: &mut InitState, failures: CallbackFailures) {
    unsafe {
        let target: Allocated<JellyfinWakeTarget> = msg_send![JellyfinWakeTarget::class(), alloc];
        let target = target.set_ivars(failures);
        let target: Retained<JellyfinWakeTarget> = msg_send![super(target), init];
        let target_obj: *mut AnyObject = Retained::into_raw(target) as *mut AnyObject;
        state.wake_target = target_obj;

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
                addObserver: target_obj,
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
            addObserver: target_obj,
            selector: sel_restart,
            name: screen_name,
            object: ptr::null_mut::<AnyObject>(),
        ];

        tracing::info!(
            target: LOG_TARGET,
            "[WAKE] subscribed to wake + screen-change notifications"
        );
    }
}

// =====================================================================
// macos_init — locates mpv's NSWindow, swizzles windowShouldClose:,
// installs the input view, sets up titlebar/theme, starts the display
// link.
// =====================================================================

unsafe fn visible_window() -> *mut AnyObject {
    unsafe {
        let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let windows: *mut AnyObject = msg_send![ns_app, windows];
        if windows.is_null() {
            return ptr::null_mut();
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
                let _: () = msg_send![w, retain];
                return w;
            }
        }
        ptr::null_mut()
    }
}

pub fn macos_init(
    _mpv: *mut c_void,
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
            let window = visible_window();
            if !window.is_null() {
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
        let mut state = INIT_STATE.lock();
        state.window = window;
        tracing::info!(target: LOG_TARGET, "[INIT] macos_init: got window={:?}", state.window);

        // Swizzle windowShouldClose: on the actual window class — mpv's
        // implementation routes through MP_KEY_CLOSE_WIN which we
        // disable. Replace with a block that requests the shutdown and
        // returns NO (the shutdown closes the window, not AppKit).
        let cls: *const AnyClass = msg_send![state.window, class];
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
        let imp = imp_implementationWithBlock(block2::RcBlock::as_ptr(&close).cast::<AnyObject>());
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
        let _: () = msg_send![state.window, setTitlebarAppearsTransparent: true];
        let _: () = msg_send![state.window, setTitleVisibility: NSWindowTitleVisibility::Hidden];
        let mask: NSWindowStyleMask = msg_send![state.window, styleMask];
        let _: () = msg_send![
            state.window,
            setStyleMask: mask | NSWindowStyleMask::FullSizeContentView
        ];

        let content_view: *mut AnyObject = msg_send![state.window, contentView];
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
        // Apply directly — we're on the main thread here. Use the lock-free
        // helper since we already hold INIT_STATE.
        apply_theme_color_to_window(state.window, K_BG_COLOR)
            .map_err(|error| PlatformInitError::backend("macOS window background", error))?;

        // Adopt the +1-retained NSView returned by the input module.
        state.input_view =
            jfn_input_macos_create_view(router, cursor, failures.clone()) as *mut AnyObject;
        if state.input_view.is_null() {
            return Err(PlatformInitError::backend(
                "macOS input view",
                "AppKit created no view",
            ));
        }
        let bounds: NSRect = msg_send![content_view, bounds];
        let _: () = msg_send![state.input_view, setFrame: bounds];
        let _: () = msg_send![
            state.input_view,
            setAutoresizingMask: NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable
        ];
        let _: () = msg_send![content_view, addSubview: state.input_view];

        let _: () = msg_send![state.window, setAcceptsMouseMovedEvents: true];
        let focused: bool = msg_send![state.window, makeFirstResponder: state.input_view];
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
        start_wake_observer(&mut state, failures.clone());

        tracing::info!(
            target: LOG_TARGET,
            "[INIT] Metal compositor initialized input_view={:?}",
            state.input_view
        );
        Ok(())
    }
}

// =====================================================================
// macos_cleanup — stop the display link, remove the input view, release
// retained AppKit handles, tear down the Rust-side compositor.
// =====================================================================

use crate::compositor::jfn_macos_compositor_cleanup;

pub fn macos_cleanup(failures: &CallbackFailures) -> Result<(), DetachError> {
    let mut state = INIT_STATE.lock();
    unsafe {
        stop_display_link(&mut state);

        if !state.input_view.is_null() {
            let _: () = msg_send![state.input_view, removeFromSuperview];
            let _: () = msg_send![state.input_view, release];
            state.input_view = ptr::null_mut();
        }

        jfn_macos_compositor_cleanup();

        if !state.window.is_null() {
            let _: () = msg_send![state.window, release];
            state.window = ptr::null_mut();
        }
    }
    drop(state);
    failures.take()
}

// =====================================================================
// macos_early_init — install JellyfinApplication as the NSApp instance,
// set the activation policy, build the App + Edit menu bar.
// =====================================================================

pub fn macos_early_init(
    playback: &CoordinatorHandle,
    router: &Arc<jfn_input::Router>,
    open_about: &Arc<dyn Fn() + Send + Sync>,
    failures: &CallbackFailures,
) -> Result<(), PlatformInitError> {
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
            return set_activation_policy(app_obj, NSApplicationActivationPolicy::Prohibited);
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

        // Allocate the App menu target (kept alive for process lifetime
        // via INIT_STATE).
        let mt: Allocated<JellyfinAppMenuTarget> = msg_send![JellyfinAppMenuTarget::class(), alloc];
        let mt = mt.set_ivars(Arc::clone(open_about));
        let mt: Retained<JellyfinAppMenuTarget> = msg_send![super(mt), init];
        let mt_obj: *mut AnyObject = Retained::into_raw(mt) as *mut AnyObject;
        INIT_STATE.lock().app_menu_target = mt_obj;

        // Subscribe to NSApplication hide/unhide and NSWorkspace sleep/wake
        // so the manager FSM can drive CEF visibility on lifecycle changes.
        install_lifecycle_observer(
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
            Some(mt_obj),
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
    }
    Ok(())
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
    target: Option<*mut AnyObject>,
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
