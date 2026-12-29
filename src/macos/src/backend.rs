#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::atomic::Ordering;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSEventType, NSPasteboard, NSPasteboardTypeString, NSScreen, NSWorkspace};
use objc2_core_foundation::{CFRunLoop, CFString, kCFRunLoopDefaultMode};
use objc2_foundation::{NSDefaultRunLoopMode, NSString, NSURL};
use objc2_io_kit::{
    IOPMAssertionCreateWithName, IOPMAssertionID, IOPMAssertionRelease, IOReturn,
    kIOPMAssertionLevelOn, kIOReturnSuccess,
};

use jfn_platform_abi::geometry::{
    Bounds, ClampError, MpvScreen, PlacedGeometry, ScreenName, TargetScreen, WindowPlacement,
    clamp_to_screen,
};
pub use jfn_platform_abi::{
    Content, DisplayBackend, JfnRect, PaintFrame, Platform, Presented, Visibility,
    VisibilityCommit, WindowDecorations,
};
use jfn_playback::CoordinatorHandle;
use jfn_playback::sink_core::RunningSink;
use jfn_playback::window_source::MpvWindowSource;

use crate::dispatch::{post_to_main, run_on_main_async, wake_main_queue};
use crate::init::{ApplicationTargets, CallbackFailures, PlayerWindow, macos_early_init};
use crate::screen::{DisplaySerialNumber, ScreenIdentity};
use jfn_platform_abi::{
    AllocError, DetachError, PlatformError, WindowStateError, points_to_pixels,
};

// =====================================================================
// IOPMLib idle inhibit. Keeps an assertion alive across calls; each call
// releases the one before it.
// =====================================================================

const K_IOPM_NULL_ASSERTION_ID: IOPMAssertionID = 0;

#[derive(Debug, thiserror::Error)]
#[error("IOKit returned {0:#x}")]
struct IdleAssertionRefused(IOReturn);

const fn io_kit(returned: IOReturn) -> Result<(), IdleAssertionRefused> {
    if returned == kIOReturnSuccess {
        Ok(())
    } else {
        Err(IdleAssertionRefused(returned))
    }
}

fn inhibit_idle(
    held: &mut IOPMAssertionID,
    level: IdleInhibitLevel,
) -> Result<(), IdleAssertionRefused> {
    let previous = std::mem::replace(held, K_IOPM_NULL_ASSERTION_ID);
    if previous != K_IOPM_NULL_ASSERTION_ID {
        io_kit(IOPMAssertionRelease(previous))?;
    }

    let assertion_type = match level {
        IdleInhibitLevel::Display => CFString::from_str("PreventUserIdleDisplaySleep"),
        IdleInhibitLevel::System => CFString::from_str("PreventUserIdleSystemSleep"),
        IdleInhibitLevel::None => return Ok(()),
    };
    let name = CFString::from_str("Jellium Desktop media playback");

    io_kit(unsafe {
        IOPMAssertionCreateWithName(
            Some(&assertion_type),
            kIOPMAssertionLevelOn,
            Some(&name),
            held,
        )
    })
}

// =====================================================================
// Window-bound queries.
// =====================================================================

/// The window's `backingScaleFactor`, or the main screen's before a window
/// exists.
pub(crate) fn macos_scale(window: &PlayerWindow) -> Result<Scale, WindowStateError> {
    let Some(window) = window.ns_window() else {
        return macos_display_scale();
    };
    let factor: f64 = unsafe { objc2::msg_send![&*window, backingScaleFactor] };
    crate::scale::scale_from_backing(factor).ok_or(WindowStateError::DisplayScale)
}

pub(crate) fn macos_window_position(
    window: &PlayerWindow,
) -> Result<Option<WindowPlacement>, WindowStateError> {
    let Some(window) = window.ns_window() else {
        return Ok(None);
    };
    unsafe {
        let screen: Option<Retained<NSScreen>> = objc2::msg_send![&*window, screen];
        let Some(screen) = screen else {
            return Ok(None);
        };
        let frame: objc2_foundation::NSRect = objc2::msg_send![&*window, frame];
        let visible = screen.visibleFrame();
        let scale = crate::scale::scale_from_backing(screen.backingScaleFactor())
            .ok_or(WindowStateError::DisplayScale)?;
        let lx = frame.origin.x - visible.origin.x;
        let ly = (visible.origin.y + visible.size.height) - (frame.origin.y + frame.size.height);
        Ok(Some(WindowPlacement::new(
            screen_unique_name(&screen).map_err(|_| WindowStateError::MonitorInfo)?,
            WindowPos {
                x: points_to_pixels(scale, lx)?,
                y: points_to_pixels(scale, ly)?,
            },
        )))
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGDisplaySerialNumber(display: u32) -> u32;
}

fn screen_unique_name(screen: &NSScreen) -> Result<Option<ScreenName>, PlatformError> {
    let localized: Retained<NSString> = unsafe { objc2::msg_send![screen, localizedName] };
    let description: Retained<AnyObject> = unsafe { objc2::msg_send![screen, deviceDescription] };
    let key = NSString::from_str("NSScreenNumber");
    let number: Option<Retained<AnyObject>> =
        unsafe { objc2::msg_send![&*description, objectForKey: &*key] };
    let number =
        number.ok_or_else(|| PlatformError::new("screen name", "the screen has no number"))?;
    let display: u32 = unsafe { objc2::msg_send![&*number, unsignedIntValue] };
    let serial = DisplaySerialNumber(unsafe { CGDisplaySerialNumber(display) });
    Ok(ScreenIdentity::parse(&localized.to_string(), serial).unique_name())
}

fn visible_bounds(screen: &NSScreen) -> Result<Bounds, ClampError> {
    let visible = screen.visibleFrame();
    let scale =
        crate::scale::scale_from_backing(screen.backingScaleFactor()).ok_or(ClampError::Scale)?;
    Ok(Bounds {
        w: points_to_pixels(scale, visible.size.width)?,
        h: points_to_pixels(scale, visible.size.height)?,
    })
}

/// Backing scale factor of the main screen. A saved position in backing
/// pixels cannot be mapped to an `NSScreen` without identity persistence, so
/// no position selects a screen here.
pub fn macos_display_scale() -> Result<Scale, WindowStateError> {
    // SAFETY: this entry point runs on the AppKit main thread.
    let mtm = unsafe { MainThreadMarker::new_unchecked() };
    NSScreen::mainScreen(mtm)
        .and_then(|screen| crate::scale::scale_from_backing(screen.backingScaleFactor()))
        .ok_or(WindowStateError::DisplayScale)
}

pub fn macos_clamp_window_geometry(g: &WindowGeometry) -> Result<PlacedGeometry, ClampError> {
    // SAFETY: this entry point runs on the AppKit main thread.
    let mtm = unsafe { MainThreadMarker::new_unchecked() };
    clamp_to_screen(
        g,
        |name| {
            for screen in NSScreen::screens(mtm).iter() {
                let unique_name =
                    screen_unique_name(&screen).map_err(|_| ClampError::MonitorInfo)?;
                if unique_name.as_ref() == Some(name) {
                    return Ok(Some(TargetScreen {
                        mpv: MpvScreen::Name(name.clone()),
                        bounds: visible_bounds(&screen)?,
                    }));
                }
            }
            Ok(None)
        },
        || {
            NSScreen::mainScreen(mtm)
                .map(|screen| visible_bounds(&screen))
                .transpose()
        },
    )
}

// jfn_input_macos_set_cursor lives in src/macos/src/input.rs (Rust).
use crate::input::{Cursor, jfn_input_macos_set_cursor};

// =====================================================================
// Message pump / NSApplication run loop / wake.
// =====================================================================

/// NSEventMask is NSUInteger; NSEventMaskAny is the bit-or of all event
/// types. The canonical macro expands to `NSUIntegerMax` (all bits set).
const NS_EVENT_MASK_ANY: u64 = u64::MAX;

/// Drain pending NSEvents without blocking, then service the default
/// CFRunLoop mode for sources that don't deliver via NSEvent (e.g.
/// CEF's wake source, GCD main-queue blocks). Used during the
/// pre-CefInitialize wait-for-VO loop where we interleave with mpv
/// events and during the PlayerWindow::attach wait-for-window loop.
pub fn macos_pump() {
    unsafe {
        // @autoreleasepool — bracket allocations from sendEvent / event
        // delivery so AppKit temporaries don't accumulate.
        let pool: *mut objc2::runtime::AnyObject =
            objc2::msg_send![objc2::class!(NSAutoreleasePool), new];
        let app: *mut objc2::runtime::AnyObject =
            objc2::msg_send![objc2::class!(NSApplication), sharedApplication];
        let distant_past: *mut objc2::runtime::AnyObject =
            objc2::msg_send![objc2::class!(NSDate), distantPast];
        loop {
            let event: *mut objc2::runtime::AnyObject = objc2::msg_send![
                app,
                nextEventMatchingMask: NS_EVENT_MASK_ANY,
                untilDate: distant_past,
                inMode: NSDefaultRunLoopMode,
                dequeue: true,
            ];
            if event.is_null() {
                break;
            }
            let _: () = objc2::msg_send![app, sendEvent: event];
        }
        let _ = CFRunLoop::run_in_mode(kCFRunLoopDefaultMode, 0.0, false);
        let _: () = objc2::msg_send![pool, drain];
    }
}

/// Block on the NSApplication run loop. Returns when wake_main_loop
/// calls `[NSApp stop:]`. `[NSApp run]` is the canonical Cocoa main
/// loop and properly services every run-loop mode CEF and AppKit care
/// about (default, event-tracking during drag, modal panels, etc.) —
/// which a hand-rolled nextEventMatchingMask loop in
/// NSDefaultRunLoopMode does not. CFRunLoop sources installed in
/// CommonModes (CEF wake source, GCD main-queue blocks) all fire from
/// inside this call without polling.
pub fn macos_run_main_loop() {
    unsafe {
        let app: *mut objc2::runtime::AnyObject =
            objc2::msg_send![objc2::class!(NSApplication), sharedApplication];
        let _: () = objc2::msg_send![app, run];
    }
}

/// Wait without a polling deadline. The caller must drain native events
/// before checking its readiness predicate, and must not drain them again
/// between that check and this wait. Queued main-thread wake blocks then
/// remain pending until this run-loop call services them.
pub(crate) fn macos_wait_for_source() {
    let _ = CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, f64::MAX, true);
}

/// `-stop:` the shared application plus a sentinel applicationDefined NSEvent
/// so the run loop wakes and exits on its next iteration.
///
/// # Safety
/// Must run on the AppKit main thread.
unsafe fn stop_app_with_sentinel(failures: &CallbackFailures) {
    unsafe {
        let pool: *mut objc2::runtime::AnyObject =
            objc2::msg_send![objc2::class!(NSAutoreleasePool), new];
        let app: *mut objc2::runtime::AnyObject =
            objc2::msg_send![objc2::class!(NSApplication), sharedApplication];
        // -stop: marks the loop for exit on its next iteration.
        let _: () = objc2::msg_send![app, stop: std::ptr::null_mut::<objc2::runtime::AnyObject>()];
        // Sentinel applicationDefined NSEvent guarantees there *is* a
        // next iteration even if no other events arrive.
        let zero_point = objc2_foundation::NSPoint { x: 0.0, y: 0.0 };
        let sentinel: *mut objc2::runtime::AnyObject = objc2::msg_send![
            objc2::class!(NSEvent),
            otherEventWithType: NSEventType::ApplicationDefined,
            location: zero_point,
            modifierFlags: 0u64,
            timestamp: 0.0f64,
            windowNumber: 0isize,
            context: std::ptr::null_mut::<objc2::runtime::AnyObject>(),
            subtype: 0i16,
            data1: 0isize,
            data2: 0isize,
        ];
        if sentinel.is_null() {
            failures.fail(DetachError::new(
                "main loop stop",
                "AppKit created no event",
            ));
        } else {
            let _: () = objc2::msg_send![app, postEvent: sentinel, atStart: true];
        }
        let _: () = objc2::msg_send![pool, drain];
    }
}

/// Stop the NSApplication run loop from any thread. Posts the stop to the
/// main queue — never inline, so the calling frame unwinds first — and wakes
/// the run loop. Fire-and-forget.
fn macos_wake_main_loop(failures: &CallbackFailures) {
    let stopping = failures.clone();
    post_to_main(move || unsafe { stop_app_with_sentinel(&stopping) });
    // Belt-and-suspenders: also wake the main CFRunLoop directly in case the
    // main thread is currently in CFRunLoopRunInMode rather than [NSApp run].
    // Harmless when [NSApp run] is active.
    let Some(main) = CFRunLoop::main() else {
        failures.fail(DetachError::new("main loop stop", "no main run loop"));
        return;
    };
    main.wake_up();
}

/// Run `work` on a side thread while the main thread pumps CFRunLoop until
/// it completes. Work that does `DispatchQueue.main.sync` (e.g. mpv's VO
/// uninit during TerminateDestroy) finishes without deadlocking main.
pub fn macos_run_blocking(
    work: jfn_platform_abi::blocking::Work,
) -> Result<(), jfn_platform_abi::BlockingError> {
    extern "C" fn sigalrm_noop(_: std::ffi::c_int) {}
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    struct Completion(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Completion {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
            // Queue a persistent main-queue item; unlike CFRunLoopWakeUp alone,
            // this survives completion between the condition check and sleep.
            wake_main_queue();
        }
    }
    let completion = Completion(done.clone());
    let t = jfn_platform_abi::blocking::spawn_preserving(work, |work| {
        use nix::sys::signal::{SigHandler, Signal, signal};
        unsafe { signal(Signal::SIGALRM, SigHandler::Handler(sigalrm_noop)) }?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        std::thread::Builder::new()
            .name("jfn-blocking".into())
            .spawn(move || {
                let _completion = completion;
                runtime.block_on(work);
            })
    })?;
    while !done.load(Ordering::Acquire) {
        let _ = CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, f64::MAX, true);
    }
    if let Err(panic) = t.join() {
        std::panic::resume_unwind(panic);
    }
    Ok(())
}

// =====================================================================
// Clipboard (NSPasteboard). Reads and writes are synchronous, so the read
// resolves its oneshot immediately on the calling thread.
// =====================================================================

/// `None` when the pasteboard holds no string.
#[must_use]
pub fn macos_clipboard_read_text_async() -> tokio::sync::oneshot::Receiver<Option<String>> {
    let pb = NSPasteboard::generalPasteboard();
    // SAFETY: reading the framework's pasteboard-type constant.
    let text = pb
        .stringForType(unsafe { NSPasteboardTypeString })
        .map(|s| s.to_string());
    let (reply, rx) = tokio::sync::oneshot::channel();
    let _ = reply.send(text);
    rx
}

/// Clears the general pasteboard and writes `text` as
/// `NSPasteboardTypeString`.
pub fn macos_clipboard_write_text(text: &str) -> Result<(), PlatformError> {
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    let written =
        pb.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString });
    if written {
        Ok(())
    } else {
        Err(PlatformError::new(
            "clipboard write",
            "the pasteboard refused the text",
        ))
    }
}

/// Open an external URL via NSWorkspace.
pub fn macos_open_external_url(url: &url::Url) -> Result<(), PlatformError> {
    let nsurl = NSURL::URLWithString(&NSString::from_str(url.as_str()))
        .ok_or_else(|| PlatformError::new("open URL", "not a URL"))?;
    open_in_workspace(&nsurl).map_err(|error| PlatformError::new("open URL", error))
}

#[derive(Debug, thiserror::Error)]
#[error("no application opened it")]
struct NotOpened;

fn open_in_workspace(url: &NSURL) -> Result<(), NotOpened> {
    if NSWorkspace::sharedWorkspace().openURL(url) {
        Ok(())
    } else {
        Err(NotOpened)
    }
}

// =====================================================================
// CAMetalLayer-based per-surface compositor. Owns:
//   - the per-surface state (NSView + CAMetalLayer + cached input texture)
//   - the Metal device / queue / pipeline (lazy-init on first alloc)
//   - the expected-size transition gate (MacosResizeGate / transition
//     clear-on-match in Compositor::present)
// CEF delivers a BGRA8 IOSurface in STRAIGHT alpha via OnAcceleratedPaint;
// we sample it into a CAMetalLayer drawable with `color.rgb *= color.a`
// in the fragment shader to convert to CoreAnimation's premultiplied
// convention. CAMetalLayer.colorspace is set from the IOSurface's
// kIOSurfaceColorSpace tag (falls back to sRGB).
// =====================================================================
use crate::compositor::Compositor;

// =====================================================================
// Backend impl
// =====================================================================

use jfn_platform_abi::{
    IdleInhibitLevel, LocalBoxFuture, MenuDelivery, MenuKind, Scale, SurfaceHandle, SurfaceSize,
    WindowGeometry, WindowPos,
};

/// MPNowPlaying-backed [`jfn_platform_abi::MediaSink`].
impl jfn_platform_abi::MediaSink for MacosPlatform {
    fn start(&self, _instance: &jfn_platform_abi::Instance) -> Result<(), PlatformError> {
        let started = crate::sink::start(self.playback.clone())?;
        *self.sink.lock() = Some(started);
        Ok(())
    }

    fn stop(&self) -> Result<(), PlatformError> {
        let running = self.sink.lock().take();
        running.map_or(Ok(()), RunningSink::stop)
    }
}

pub struct MacosPlatform {
    playback: CoordinatorHandle,
    router: std::sync::Arc<jfn_input::Router>,
    window_source: MpvWindowSource,
    /// Shared with the hosts, the compositor and the main-queue blocks that
    /// act on the window.
    window: std::sync::Arc<PlayerWindow>,
    compositor: std::sync::Arc<Compositor>,
    menu: crate::menu::NsMenuHost,
    /// `Some` from early init on, except in a CEF subprocess.
    application_targets: parking_lot::Mutex<Option<ApplicationTargets>>,
    /// The process's GPU device, handed over by [`Platform::init`]; every
    /// surface allocated after that presents with it.
    gpu: std::sync::OnceLock<std::sync::Arc<jfn_gpu_paint::Surfaces>>,
    idle_assertion: parking_lot::Mutex<IOPMAssertionID>,
    open_about: std::sync::Arc<dyn Fn() + Send + Sync>,
    cursor: std::sync::Arc<parking_lot::Mutex<Cursor>>,
    failures: CallbackFailures,
    mpv_host: crate::mpv_host::MacosMpvHost,
    cef_host: crate::cef_host::MacosCefHost,
    /// `Some` from the media session's start until its stop.
    sink: parking_lot::Mutex<Option<RunningSink>>,
}

impl Platform for MacosPlatform {
    fn display(&self) -> DisplayBackend {
        DisplayBackend::MacOS
    }

    fn default_window_decorations(&self) -> WindowDecorations {
        WindowDecorations::ServerThemed
    }

    fn early_init(&self) -> Result<(), jfn_platform_abi::PlatformInitError> {
        *self.application_targets.lock() = macos_early_init(
            &self.playback,
            &self.router,
            &self.open_about,
            &self.failures,
        )?;
        Ok(())
    }

    fn init<'a>(
        &'a self,
        _access: &'a jfn_platform_abi::LifecycleAccess,
        rt: &'a tokio::runtime::Handle,
        gpu: std::sync::Arc<jfn_gpu_paint::Surfaces>,
        _mpv: *mut c_void,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::PlatformInitError>> {
        Box::pin(async move {
            rt.spawn(crate::mpv_host::follow_mpv_display_refresh(
                self.playback.subscribe_events(),
                gpu.refresh().clone(),
            ));
            self.gpu.set(gpu).map_err(|_| {
                jfn_platform_abi::PlatformInitError::backend(
                    "macOS GPU device installation",
                    "already initialized",
                )
            })?;
            self.window.attach(
                &self.playback,
                std::sync::Arc::clone(&self.router),
                std::sync::Arc::clone(&self.cursor),
                &self.failures,
            )
        })
    }

    fn cleanup<'a>(
        &'a self,
        _access: &'a jfn_platform_abi::LifecycleAccess,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::DetachError>> {
        Box::pin(async {
            self.window.detach(&self.compositor);
            Ok(())
        })
    }

    // mpv's window is gone by the time this runs and AppKit owns nothing past
    // cleanup
    fn post_window_cleanup(
        &self,
        _access: &jfn_platform_abi::LifecycleAccess,
    ) -> Result<(), jfn_platform_abi::HostReleaseError> {
        Ok(())
    }

    fn window_decoration_options(&self) -> jfn_platform_abi::DecorationOptions {
        jfn_platform_abi::DecorationOptions::all()
    }

    // the decorations setting has no effect here
    fn window_decorations_supported(&self) -> bool {
        false
    }

    // AppKit draws the titlebar; the app draws none
    fn effective_decorations(&self) -> jfn_platform_abi::EffectiveDecorations {
        jfn_platform_abi::EffectiveDecorations::ServerSide
    }

    // CEF runs hardware-accelerated on macOS
    fn shared_texture_supported(&self) -> bool {
        true
    }

    // the shared-texture answer is fixed; nothing revises it
    fn set_shared_texture_unsupported(&self) {}

    // the external pump ties CefInitialize to the run loop the boot wait owns
    fn cef_init_precedes_mpv_window(&self) -> bool {
        false
    }

    // NSPasteboard is not readable by another app without focus
    fn web_paste_reads_clipboard(&self) -> bool {
        true
    }

    fn alloc_web_overlay(&self) -> Result<SurfaceHandle, AllocError> {
        // Surfaces exist from platform init on; before it there is nothing to
        // present one with.
        let gpu = self.gpu.get().ok_or(AllocError::Uninitialized)?;
        Ok(SurfaceHandle::from_ptr(self.compositor.alloc_surface(
            jfn_platform_abi::Overlay::Web,
            std::sync::Arc::clone(gpu),
        )?))
    }

    fn alloc_shell_overlay(&self) -> Result<SurfaceHandle, AllocError> {
        let gpu = self.gpu.get().ok_or(AllocError::Uninitialized)?;
        Ok(SurfaceHandle::from_ptr(self.compositor.alloc_surface(
            jfn_platform_abi::Overlay::Shell,
            std::sync::Arc::clone(gpu),
        )?))
    }

    fn free_surface(&self, s: SurfaceHandle) -> Result<(), jfn_platform_abi::DetachError> {
        self.compositor.free_surface(s.as_ptr());
        Ok(())
    }

    fn surface_present<'a>(
        &self,
        s: SurfaceHandle,
        frame: PaintFrame<'a>,
    ) -> Result<Presented, PaintFrame<'a>> {
        let presented = match frame.content() {
            Content::Accelerated(tex) => self.compositor.present(s.as_ptr(), tex, &self.failures),
            // CEF on macOS runs hardware-accelerated
            // (shared_texture_supported = true), so this is only reachable
            // with --disable-gpu-compositing; the painter draws both frame
            // kinds, so there is nothing to gain by refusing one.
            Content::Software {
                size,
                pixels,
                dirty,
            } => self
                .compositor
                .present_software(s.as_ptr(), pixels, *size, dirty, &self.failures),
        };
        presented.ok_or(frame)
    }

    fn surface_resize(&self, s: SurfaceHandle, size: SurfaceSize) {
        self.compositor
            .resize(s.as_ptr(), size, self.failures.clone());
    }

    fn surface_window_target(&self, s: SurfaceHandle) -> Option<jfn_platform_abi::WindowTarget> {
        self.compositor.window_target(s.as_ptr())
    }

    fn set_surface_visibility(&self, s: SurfaceHandle, visibility: Visibility) -> VisibilityCommit {
        self.compositor.set_visibility(s.as_ptr(), visibility)
    }

    fn menu_delivery(&self, _kind: MenuKind) -> MenuDelivery<'_> {
        MenuDelivery::Host(&self.menu)
    }

    fn mpv_host(&self) -> &dyn jfn_platform_abi::MpvHost {
        &self.mpv_host
    }

    fn cef_host(&self) -> Option<&dyn jfn_platform_abi::CefHost> {
        Some(&self.cef_host)
    }

    fn media_session(&self) -> &dyn jfn_platform_abi::MediaSink {
        self
    }

    fn cef_paths(&self) -> std::io::Result<jfn_platform_abi::CefPaths> {
        let exe = std::env::current_exe().and_then(std::fs::canonicalize)?;
        let app_contents = exe
            .parent()
            .and_then(|p| p.parent())
            .ok_or_else(|| std::io::Error::other("the executable is not inside an app bundle"))?;
        let framework = app_contents
            .join("Frameworks")
            .join("Chromium Embedded Framework.framework");
        Ok(jfn_platform_abi::CefPaths {
            framework_dir_path: Some(framework),
            browser_subprocess_path: Some(exe),
            ..Default::default()
        })
    }

    fn set_fullscreen(&self, v: bool) -> Result<(), PlatformError> {
        self.playback
            .player()
            .mpv()
            .and_then(|mpv| mpv.set_fullscreen(v))
            .map_err(|error| PlatformError::new("fullscreen", error))
    }

    fn toggle_fullscreen(&self) -> Result<(), PlatformError> {
        self.playback
            .player()
            .mpv()
            .and_then(|mpv| mpv.toggle_fullscreen())
            .map_err(|error| PlatformError::new("fullscreen toggle", error))
    }

    fn resize_gate(&self) -> Option<&dyn jfn_platform_abi::ResizeGate> {
        Some(&self.compositor.resize_gate)
    }

    // AppKit draws the titlebar
    fn titlebar_controls(&self) -> Option<&dyn jfn_platform_abi::TitlebarControls> {
        None
    }

    fn scale(&self) -> Result<Scale, jfn_platform_abi::WindowStateError> {
        macos_scale(&self.window)
    }

    fn display_scale(&self, at: Option<WindowPos>) -> Result<Scale, PlatformError> {
        crate::scale::display_scale(at).map_err(|error| PlatformError::new("display scale", error))
    }

    // mpv creates the NSWindow; ingest's extent cell is its live geometry
    fn window_owner(&self) -> jfn_platform_abi::WindowOwner<'_> {
        jfn_platform_abi::WindowOwner::Mpv(&self.window_source)
    }

    fn window_position(
        &self,
    ) -> Result<Option<WindowPlacement>, jfn_platform_abi::WindowStateError> {
        macos_window_position(&self.window)
    }

    fn clamp_window_geometry(
        &self,
        g: &WindowGeometry,
    ) -> Result<PlacedGeometry, jfn_platform_abi::geometry::ClampError> {
        macos_clamp_window_geometry(g)
    }

    fn pump(&self) {
        macos_pump();
    }

    // main stays in `[NSApp run]`, the AppKit loop, until it is stopped
    fn run_main_loop(&self) -> LocalBoxFuture<'_, ()> {
        Box::pin(async { macos_run_main_loop() })
    }

    fn wake_main_loop(&self) {
        macos_wake_main_loop(&self.failures);
    }

    fn set_cursor(
        &self,
        shape: jfn_platform_abi::cursor::CursorShape,
    ) -> Result<(), PlatformError> {
        jfn_input_macos_set_cursor(&self.cursor, shape);
        Ok(())
    }

    fn set_idle_inhibit(&self, level: IdleInhibitLevel) -> Result<(), PlatformError> {
        inhibit_idle(&mut self.idle_assertion.lock(), level)
            .map_err(|error| PlatformError::new("idle inhibition", error))
    }

    fn follow_theme_color(
        &self,
        rt: &tokio::runtime::Handle,
        mut theme_color: tokio::sync::watch::Receiver<jfn_color::Rgb>,
    ) -> Result<(), PlatformError> {
        theme_color.mark_changed();
        let failures = self.failures.clone();
        let window = std::sync::Arc::clone(&self.window);
        rt.spawn(async move {
            while theme_color.changed().await.is_ok() {
                let color = *theme_color.borrow_and_update();
                let failures = failures.clone();
                let window = std::sync::Arc::clone(&window);
                run_on_main_async(move || {
                    if let Err(error) = window.apply_theme_color(color.packed()) {
                        failures.fail(DetachError::new("titlebar theme color", error));
                    }
                });
            }
        });
        Ok(())
    }

    fn clipboard_read_text_async(
        &self,
    ) -> Result<tokio::sync::oneshot::Receiver<Option<String>>, PlatformError> {
        Ok(macos_clipboard_read_text_async())
    }

    fn clipboard_write_text(&self, text: &str) -> Result<(), PlatformError> {
        macos_clipboard_write_text(text)
    }

    fn open_external_url(&self, url: &url::Url) -> Result<(), PlatformError> {
        macos_open_external_url(url)
    }

    fn open_path(&self, path: &std::path::Path) -> Result<(), PlatformError> {
        let url = NSURL::from_file_path(path)
            .ok_or_else(|| PlatformError::new("open path", "not a file path"))?;
        open_in_workspace(&url).map_err(|error| PlatformError::new("open path", error))
    }

    fn run_blocking(
        &self,
        work: jfn_platform_abi::blocking::Work,
    ) -> LocalBoxFuture<'_, Result<(), jfn_platform_abi::BlockingError>> {
        Box::pin(async move { macos_run_blocking(work) })
    }
}

pub fn make_macos_platform(
    playback: CoordinatorHandle,
    router: std::sync::Arc<jfn_input::Router>,
    open_about: std::sync::Arc<dyn Fn() + Send + Sync>,
) -> Box<dyn Platform> {
    let failures = CallbackFailures::new(playback.shutdown().clone());
    let window = std::sync::Arc::new(PlayerWindow::default());
    Box::new(MacosPlatform {
        router,
        compositor: std::sync::Arc::new(Compositor::new(std::sync::Arc::clone(&window))),
        menu: crate::menu::NsMenuHost::new(std::sync::Arc::clone(&window)),
        application_targets: parking_lot::Mutex::new(None),
        window_source: MpvWindowSource::new(playback.clone()),
        cursor: std::sync::Arc::new(parking_lot::Mutex::new(Cursor::new())),
        mpv_host: crate::mpv_host::MacosMpvHost {
            playback: playback.clone(),
            window: std::sync::Arc::clone(&window),
        },
        cef_host: crate::cef_host::MacosCefHost {
            pump: crate::cef_pump::MessagePump::new(failures.clone()),
            window: std::sync::Arc::clone(&window),
            shutdown: playback.shutdown().clone(),
        },
        window,
        failures,
        sink: parking_lot::Mutex::new(None),
        playback,
        gpu: std::sync::OnceLock::new(),
        idle_assertion: parking_lot::Mutex::new(K_IOPM_NULL_ASSERTION_ID),
        open_about,
    })
}
