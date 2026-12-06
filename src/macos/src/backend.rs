#![allow(non_snake_case)]

use std::ffi::{c_int, c_void};
use std::sync::atomic::Ordering;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString, NSScreen, NSWorkspace};
use objc2_core_foundation::{CFRunLoop, CFString, kCFRunLoopDefaultMode};
use objc2_foundation::{NSDefaultRunLoopMode, NSString, NSURL};
use objc2_io_kit::{
    IOPMAssertionCreateWithName, IOPMAssertionID, IOPMAssertionRelease, kIOPMAssertionLevelOn,
    kIOReturnSuccess,
};

use jfn_platform_abi::geometry::{
    Bounds, ClampError, MpvScreen, PlacedGeometry, ScreenName, TargetScreen, WindowPlacement,
    clamp_to_screen,
};
pub use jfn_platform_abi::{
    Content, DisplayBackend, JfnRect, PaintFrame, Platform, Presented, Visibility,
    VisibilityCommit, WindowDecorations,
};

// =====================================================================
// State-bound bodies ported to native Rust. Each reaches the AppKit
// NSWindow* through the jfn_macos_get_window() accessor (C++ still owns
// g_window for now); call paths and side-effects mirror the original.
// =====================================================================

// jfn_macos_get_window + jfn_macos_apply_theme_color_on_main are now
// Rust-side (see src/macos/src/init.rs).
use crate::dispatch::{post_to_main, run_on_main_async, wake_main_queue};
use crate::init::{jfn_macos_apply_theme_color_on_main, jfn_macos_get_window};
use crate::screen::{DisplaySerialNumber, ScreenIdentity};
use jfn_platform_abi::{PointsToPixelsError, points_to_pixels};

/// Tint AppKit fills behind mpv's CAMetalLayer / NSWindow root so the
/// resize-gap stale-texture window (which AGENTS.md explicitly accepts
/// over stretching) matches mpv's own background — no visible flash.
/// Hops to the main queue when called from another thread.
pub fn macos_set_theme_color(rgb: u32) {
    run_on_main_async(move || jfn_macos_apply_theme_color_on_main(rgb));
}

// =====================================================================
// IOPMLib idle inhibit. Keeps an assertion alive across calls; level==0
// releases it. Levels: 0=None, 1=System, 2=Display.
// =====================================================================

const K_IOPM_NULL_ASSERTION_ID: IOPMAssertionID = 0;

static G_IDLE_ASSERTION: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(K_IOPM_NULL_ASSERTION_ID);

pub fn macos_set_idle_inhibit(level: c_int) {
    // Release any active assertion first (matches C++ behavior on every
    // call, not just level == None).
    let prev = G_IDLE_ASSERTION.swap(K_IOPM_NULL_ASSERTION_ID, Ordering::SeqCst);
    if prev != K_IOPM_NULL_ASSERTION_ID {
        let _ = IOPMAssertionRelease(prev);
    }

    // Levels: None=0, System=1, Display=2. kIOPMAssertionTypePrevent* are
    // CFSTR() macros with no linker symbol, so build the CFStrings here.
    let assertion_type = match level {
        2 => CFString::from_str("PreventUserIdleDisplaySleep"),
        1 => CFString::from_str("PreventUserIdleSystemSleep"),
        _ => return,
    };
    let name = CFString::from_str("Jellium Desktop media playback");

    let mut id: IOPMAssertionID = K_IOPM_NULL_ASSERTION_ID;
    // SAFETY: both strings are live for the call and `id` is a valid slot.
    let rc = unsafe {
        IOPMAssertionCreateWithName(
            Some(&assertion_type),
            kIOPMAssertionLevelOn,
            Some(&name),
            &mut id,
        )
    };
    if rc == kIOReturnSuccess && id != K_IOPM_NULL_ASSERTION_ID {
        G_IDLE_ASSERTION.store(id, Ordering::SeqCst);
    }
}

// =====================================================================
// Window-bound queries. g_window stays C-owned for the moment; both
// route through the jfn_macos_get_window() accessor.
// =====================================================================

/// The window's `backingScaleFactor`, or the main screen's before a window
/// exists.
pub fn macos_scale() -> Scale {
    unsafe {
        let win = jfn_macos_get_window();
        if !win.is_null() {
            return crate::scale::report_backing(
                "window",
                Some(objc2::msg_send![win, backingScaleFactor]),
            );
        }
    }
    macos_display_scale()
}

pub fn macos_window_position() -> Result<Option<WindowPlacement>, PointsToPixelsError> {
    unsafe {
        let win = jfn_macos_get_window();
        if win.is_null() {
            return Ok(None);
        }
        let screen: Option<Retained<NSScreen>> = objc2::msg_send![win, screen];
        let Some(screen) = screen else {
            return Ok(None);
        };
        let frame: objc2_foundation::NSRect = objc2::msg_send![win, frame];
        let visible = screen.visibleFrame();
        let scale =
            crate::scale::report_backing("window screen", Some(screen.backingScaleFactor()));
        let lx = frame.origin.x - visible.origin.x;
        let ly = (visible.origin.y + visible.size.height) - (frame.origin.y + frame.size.height);
        Ok(Some(WindowPlacement::new(
            screen_unique_name(&screen),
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

fn screen_unique_name(screen: &NSScreen) -> Option<ScreenName> {
    let localized: Retained<NSString> = unsafe { objc2::msg_send![screen, localizedName] };
    let description: Retained<AnyObject> = unsafe { objc2::msg_send![screen, deviceDescription] };
    let key = NSString::from_str("NSScreenNumber");
    let number: Option<Retained<AnyObject>> =
        unsafe { objc2::msg_send![&*description, objectForKey: &*key] };
    let display: u32 = match number {
        Some(number) => unsafe { objc2::msg_send![&*number, unsignedIntValue] },
        None => 0,
    };
    let serial = DisplaySerialNumber(unsafe { CGDisplaySerialNumber(display) });
    ScreenIdentity::parse(&localized.to_string(), serial).unique_name()
}

fn visible_bounds(screen: &NSScreen, source: &str) -> Result<Bounds, PointsToPixelsError> {
    let visible = screen.visibleFrame();
    let scale = crate::scale::report_backing(source, Some(screen.backingScaleFactor()));
    Ok(Bounds {
        w: points_to_pixels(scale, visible.size.width)?,
        h: points_to_pixels(scale, visible.size.height)?,
    })
}

/// Backing scale factor of the main screen. A saved position in backing
/// pixels cannot be mapped to an `NSScreen` without identity persistence, so
/// no position selects a screen here.
pub fn macos_display_scale() -> Scale {
    // SAFETY: this entry point runs on the AppKit main thread.
    let mtm = unsafe { MainThreadMarker::new_unchecked() };
    crate::scale::report_backing(
        "main screen",
        NSScreen::mainScreen(mtm).map(|s| s.backingScaleFactor()),
    )
}

pub fn macos_clamp_window_geometry(g: &WindowGeometry) -> Result<PlacedGeometry, ClampError> {
    // SAFETY: this entry point runs on the AppKit main thread.
    let mtm = unsafe { MainThreadMarker::new_unchecked() };
    clamp_to_screen(
        g,
        |name| {
            for screen in NSScreen::screens(mtm).iter() {
                if screen_unique_name(&screen).as_ref() == Some(name) {
                    return Ok(Some(TargetScreen {
                        mpv: MpvScreen::Name(name.clone()),
                        bounds: visible_bounds(&screen, "saved screen")?,
                    }));
                }
            }
            Ok(None)
        },
        || {
            NSScreen::mainScreen(mtm)
                .map(|screen| visible_bounds(&screen, "main screen"))
                .transpose()
                .map_err(ClampError::from)
        },
    )
}

// macos_early_init / macos_init / macos_cleanup + jfn_macos_get_input_view
// now live in src/macos/src/init.rs.
use crate::init::{macos_cleanup, macos_early_init, macos_init};

// jfn_input_macos_set_cursor lives in src/macos/src/input.rs (Rust).
use crate::input::jfn_input_macos_set_cursor;

// =====================================================================
// Fullscreen — thin pass-through to mpv. The actual style/state
// transitions are driven through mpv's macOS VO. We keep the no-mpv
// guard to match the original behavior.
// =====================================================================

use jfn_mpv::api::{jfn_mpv_set_fullscreen, jfn_mpv_toggle_fullscreen};
use jfn_mpv::boot::jfn_mpv_handle_get;

pub fn macos_set_fullscreen(fullscreen: bool) {
    if jfn_mpv_handle_get().is_null() {
        return;
    }
    jfn_mpv_set_fullscreen(fullscreen);
}

pub fn macos_toggle_fullscreen() {
    if jfn_mpv_handle_get().is_null() {
        return;
    }
    jfn_mpv_toggle_fullscreen();
}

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
/// events and during the macos_init wait-for-window loop.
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

/// Wakeup hook to install with `mpv_set_wakeup_callback`. Bridges mpv's
/// foreign-thread wakeup notification into a dispatch on the main queue,
/// which causes `CFRunLoopRunInMode(default, _, returnAfterSourceHandled=1)`
/// to return promptly. Used during the pre-CefInitialize VO-wait loop so
/// the main thread can block on the run loop instead of polling
/// `mpv_wait_event(0)`. The block is a no-op — the side effect is the run
/// loop wake.
///
/// # Safety
/// Called by mpv from an arbitrary thread; `_data` is unused, so any value
/// (including null) is fine.
pub unsafe extern "C" fn macos_mpv_wakeup_cb(_data: *mut c_void) {
    wake_main_queue();
}

/// Pump pending NSEvents (non-blocking), then block on `CFRunLoopRunInMode`
/// until a source fires (e.g. the dispatch-async block posted by
/// `macos_mpv_wakeup_cb`, a CEF wake source, or a GCD main-queue block) or
/// `seconds` elapses. `returnAfterSourceHandled` is true: the call returns
/// as soon as the run loop services one source. Used by the VO-wait loop.
pub fn macos_pump_block(seconds: f64) {
    macos_pump();
    // SAFETY: reading the framework's run-loop mode constant.
    let _ = CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, seconds, true);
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
unsafe fn stop_app_with_sentinel() {
    unsafe {
        let pool: *mut objc2::runtime::AnyObject =
            objc2::msg_send![objc2::class!(NSAutoreleasePool), new];
        let app: *mut objc2::runtime::AnyObject =
            objc2::msg_send![objc2::class!(NSApplication), sharedApplication];
        // -stop: marks the loop for exit on its next iteration.
        let _: () = objc2::msg_send![app, stop: std::ptr::null_mut::<objc2::runtime::AnyObject>()];
        // Sentinel applicationDefined NSEvent guarantees there *is* a
        // next iteration even if no other events arrive.
        // NSEventTypeApplicationDefined == 15.
        const NS_EVENT_TYPE_APPLICATION_DEFINED: u64 = 15;
        let zero_point = objc2_foundation::NSPoint { x: 0.0, y: 0.0 };
        let sentinel: *mut objc2::runtime::AnyObject = objc2::msg_send![
            objc2::class!(NSEvent),
            otherEventWithType: NS_EVENT_TYPE_APPLICATION_DEFINED,
            location: zero_point,
            modifierFlags: 0u64,
            timestamp: 0.0f64,
            windowNumber: 0isize,
            context: std::ptr::null_mut::<objc2::runtime::AnyObject>(),
            subtype: 0i16,
            data1: 0isize,
            data2: 0isize,
        ];
        if !sentinel.is_null() {
            let _: () = objc2::msg_send![app, postEvent: sentinel, atStart: true];
        }
        let _: () = objc2::msg_send![pool, drain];
    }
}

/// Stop the NSApplication run loop from any thread. Posts the stop to the
/// main queue — never inline, so the calling frame unwinds first — and wakes
/// the run loop. Fire-and-forget.
pub fn macos_wake_main_loop() {
    post_to_main(|| unsafe { stop_app_with_sentinel() });
    // Belt-and-suspenders: also wake the main CFRunLoop directly in case the
    // main thread is currently in CFRunLoopRunInMode rather than [NSApp run].
    // Harmless when [NSApp run] is active.
    if let Some(rl) = CFRunLoop::main() {
        rl.wake_up();
    }
}

/// Run `work` on a side thread while the main thread pumps CFRunLoop until
/// it completes. Work that does `DispatchQueue.main.sync` (e.g. mpv's VO
/// uninit during TerminateDestroy) finishes without deadlocking main.
///
/// The side thread drives `work` on a runtime of its own, with the timer a
/// bounded wait in it needs: main is in its run loop here, not in a runtime.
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
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        std::thread::Builder::new()
            .name("jfn-blocking".into())
            .spawn(move || {
                let _completion = completion;
                use nix::sys::signal::{SigHandler, Signal, signal};
                let _ = unsafe { signal(Signal::SIGALRM, SigHandler::Handler(sigalrm_noop)) };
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
// callback fires inline on the calling thread.
// =====================================================================

/// `None` when the pasteboard holds no string.
pub fn macos_clipboard_read_text_async(on_done: OnText) {
    let pb = NSPasteboard::generalPasteboard();
    // SAFETY: reading the framework's pasteboard-type constant.
    let text = pb
        .stringForType(unsafe { NSPasteboardTypeString })
        .map(|s| s.to_string());
    on_done(text.as_deref());
}

/// Clears the general pasteboard and writes `text` as
/// `NSPasteboardTypeString`.
pub fn macos_clipboard_write_text(text: &str) {
    let pb = NSPasteboard::generalPasteboard();
    unsafe {
        pb.clearContents();
        let _ = pb.setString_forType(&NSString::from_str(text), NSPasteboardTypeString);
    }
}

/// Open an external URL via NSWorkspace.
pub fn macos_open_external_url(url: &str) {
    if url.is_empty() {
        return;
    }
    let Some(nsurl) = NSURL::URLWithString(&NSString::from_str(url)) else {
        return;
    };
    let _ = NSWorkspace::sharedWorkspace().openURL(&nsurl);
}

// =====================================================================
// CAMetalLayer-based per-surface compositor. Owns:
//   - the per-surface state (NSView + CAMetalLayer + cached input texture)
//   - the surface stack (bottom-to-top, set by macos_apply_stack)
//   - the Metal device / queue / pipeline (lazy-init on first alloc)
//   - the expected-size transition gate (MacosResizeGate / transition
//     clear-on-match in macos_surface_present)
// CEF delivers a BGRA8 IOSurface in STRAIGHT alpha via OnAcceleratedPaint;
// we sample it into a CAMetalLayer drawable with `color.rgb *= color.a`
// in the fragment shader to convert to CoreAnimation's premultiplied
// convention. CAMetalLayer.colorspace is set from the IOSurface's
// kIOSurfaceColorSpace tag (falls back to sRGB).
// =====================================================================
use crate::compositor::{
    macos_alloc_surface, macos_apply_stack, macos_free_surface, macos_set_surface_visibility,
    macos_surface_present, macos_surface_present_software, macos_surface_resize,
    macos_surface_window_target,
};

// =====================================================================
// Backend impl
// =====================================================================

use jfn_platform_abi::{
    IdleInhibitLevel, LocalBoxFuture, MenuDelivery, MenuKind, OnText, Scale, SurfaceHandle,
    SurfaceSize, WindowGeometry, WindowPos,
};

/// MPNowPlaying-backed [`jfn_platform_abi::MediaSink`].
struct NowPlayingSink;

impl jfn_platform_abi::MediaSink for NowPlayingSink {
    fn start(&self, _instance: &jfn_platform_abi::Instance) {
        jfn_macos_sink::jfn_macos_sink_start();
    }

    fn stop(&self) {
        jfn_macos_sink::jfn_macos_sink_stop();
    }
}

pub struct MacosPlatform {
    /// The process's GPU device, handed over by [`Platform::init`]; every
    /// surface allocated after that presents with it.
    gpu: std::sync::OnceLock<std::sync::Arc<jfn_gpu_paint::Surfaces>>,
}

impl Platform for MacosPlatform {
    fn display(&self) -> DisplayBackend {
        DisplayBackend::MacOS
    }

    fn default_window_decorations(&self) -> WindowDecorations {
        WindowDecorations::ServerThemed
    }

    fn early_init(&self) {
        macos_early_init();
    }

    fn init<'a>(
        &'a self,
        _access: &'a jfn_platform_abi::LifecycleAccess,
        _rt: &'a tokio::runtime::Handle,
        gpu: std::sync::Arc<jfn_gpu_paint::Surfaces>,
        mpv: *mut c_void,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::PlatformInitError>> {
        Box::pin(async move {
            self.gpu.set(gpu).map_err(|_| {
                jfn_platform_abi::PlatformInitError::backend(
                    "macOS GPU device installation",
                    "already initialized",
                )
            })?;
            macos_init(mpv)
        })
    }

    fn cleanup<'a>(
        &'a self,
        _access: &'a jfn_platform_abi::LifecycleAccess,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::DetachError>> {
        Box::pin(async {
            macos_cleanup();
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

    fn alloc_surface(
        &self,
        initial: Visibility,
        _placement: jfn_platform_abi::SurfacePlacement,
    ) -> SurfaceHandle {
        // Surfaces exist from platform init on; before it there is nothing to
        // present one with.
        let Some(gpu) = self.gpu.get() else {
            tracing::error!(target: "Platform", "surface allocated before platform init");
            return SurfaceHandle::NONE;
        };
        SurfaceHandle::from_ptr(macos_alloc_surface(initial, std::sync::Arc::clone(gpu)))
    }

    fn free_surface(&self, s: SurfaceHandle) {
        macos_free_surface(s.as_ptr());
    }

    fn surface_present<'a>(
        &self,
        s: SurfaceHandle,
        frame: PaintFrame<'a>,
    ) -> Result<Presented, PaintFrame<'a>> {
        let presented = match frame.content() {
            Content::Accelerated(tex) => macos_surface_present(s.as_ptr(), tex),
            // CEF on macOS runs hardware-accelerated
            // (shared_texture_supported = true), so this is only reachable
            // with --disable-gpu-compositing; the painter draws both frame
            // kinds, so there is nothing to gain by refusing one.
            Content::Software {
                size,
                pixels,
                dirty,
            } => macos_surface_present_software(s.as_ptr(), pixels, *size, dirty),
        };
        presented.ok_or(frame)
    }

    fn surface_resize(&self, s: SurfaceHandle, size: SurfaceSize) {
        macos_surface_resize(s.as_ptr(), size);
    }

    fn surface_window_target(&self, s: SurfaceHandle) -> Option<jfn_platform_abi::WindowTarget> {
        macos_surface_window_target(s.as_ptr())
    }

    fn set_surface_visibility(&self, s: SurfaceHandle, visibility: Visibility) -> VisibilityCommit {
        macos_set_surface_visibility(s.as_ptr(), visibility)
    }

    fn apply_stack(&self, ordered: &[SurfaceHandle]) -> Result<(), jfn_platform_abi::StackError> {
        // `SurfaceHandle` is `#[repr(transparent)]` over `*mut c_void`, so the
        // slice pointer reinterprets directly.
        macos_apply_stack(ordered.as_ptr() as *const *mut c_void, ordered.len());
        Ok(())
    }

    fn menu_delivery(&self, _kind: MenuKind) -> MenuDelivery<'_> {
        MenuDelivery::Host(&crate::menu::NsMenuHost)
    }

    fn mpv_host(&self) -> &dyn jfn_platform_abi::MpvHost {
        &crate::mpv_host::MacosMpvHost
    }

    fn cef_host(&self) -> Option<&dyn jfn_platform_abi::CefHost> {
        Some(&crate::cef_host::MacosCefHost)
    }

    fn media_session(&self) -> &dyn jfn_platform_abi::MediaSink {
        &NowPlayingSink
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

    fn set_fullscreen(&self, v: bool) {
        macos_set_fullscreen(v);
    }

    fn toggle_fullscreen(&self) {
        macos_toggle_fullscreen();
    }

    fn resize_gate(&self) -> Option<&dyn jfn_platform_abi::ResizeGate> {
        Some(&crate::compositor::MACOS_RESIZE_GATE)
    }

    // AppKit draws the titlebar
    fn titlebar_controls(&self) -> Option<&dyn jfn_platform_abi::TitlebarControls> {
        None
    }

    fn scale(&self) -> Result<Scale, jfn_platform_abi::WindowStateError> {
        Ok(macos_scale())
    }

    fn display_scale(&self, at: Option<WindowPos>) -> Scale {
        crate::scale::display_scale(at)
    }

    // mpv creates the NSWindow; ingest's extent cell is its live geometry
    fn window_owner(&self) -> jfn_platform_abi::WindowOwner<'_> {
        jfn_platform_abi::WindowOwner::Mpv(&jfn_playback::window_source::MPV_WINDOW_SOURCE)
    }

    fn window_position(
        &self,
    ) -> Result<Option<WindowPlacement>, jfn_platform_abi::WindowStateError> {
        Ok(macos_window_position()?)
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
        macos_wake_main_loop();
    }

    fn set_cursor(&self, shape: jfn_platform_abi::cursor::CursorShape) {
        jfn_input_macos_set_cursor(shape.as_raw());
    }

    fn set_idle_inhibit(&self, level: IdleInhibitLevel) {
        macos_set_idle_inhibit(level as c_int);
    }

    fn set_theme_color(&self, rgb: u32) {
        macos_set_theme_color(rgb);
    }

    fn clipboard_read_text_async(&self, on_done: OnText) {
        macos_clipboard_read_text_async(on_done);
    }

    fn clipboard_write_text(&self, text: &str) {
        macos_clipboard_write_text(text);
    }

    fn open_external_url(&self, url: &str) {
        macos_open_external_url(url);
    }

    fn open_path(&self, path: &std::path::Path) {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }

    fn run_blocking(
        &self,
        work: jfn_platform_abi::blocking::Work,
    ) -> LocalBoxFuture<'_, Result<(), jfn_platform_abi::BlockingError>> {
        Box::pin(async move { macos_run_blocking(work) })
    }
}

pub fn make_macos_platform() -> Box<dyn Platform> {
    Box::new(MacosPlatform {
        gpu: std::sync::OnceLock::new(),
    })
}
