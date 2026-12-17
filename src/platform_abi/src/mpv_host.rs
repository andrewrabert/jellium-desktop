//! How the platform hosts mpv: pre-create environment, host-window
//! readiness, the VO wait loop, and severing host links at teardown.
//!
//! No mpv types appear here — shared code owns all mpv event handling via
//! its [`VoPump`], and the platform owns only the wait strategy.

use crate::{LocalBoxFuture, WindowDecorations};

/// Whether the boot event pump may block after checking readiness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoWait {
    /// Service queued events without blocking a native run loop.
    Drain,
    /// Wait for an mpv event or an explicit host-readiness wakeup.
    Event,
}

/// The application's side of the VO wait: one turn drains pending events and
/// says whether startup has ended.
pub trait VoPump {
    fn turn(&mut self, wait: VoWait) -> LocalBoxFuture<'_, std::ops::ControlFlow<()>>;
}

/// Platform side of mpv's lifecycle. Defaults cover backends where mpv
/// needs no host preparation and the generic blocking wait suffices.
pub trait MpvHost: Send + Sync {
    /// Prepare the process environment for mpv. Runs before `mpv_create`;
    /// position-critical setup (window-ownership proxies, env vars mpv
    /// reads during init) belongs here. `configured` is the user's explicit
    /// decoration preference; `None` leaves the choice to the platform.
    /// An error means mpv cannot be hosted and startup must not go on.
    fn prepare<'a>(
        &'a self,
        _configured: Option<WindowDecorations>,
        _gpu: &'a jfn_gpu_paint::Surfaces,
    ) -> LocalBoxFuture<'a, Result<(), crate::PlatformInitError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// Whether the host window state mpv's VO depends on (scale, first
    /// configure) is known. Gates VO-startup completion — not VO state
    /// itself, which mpv owns.
    fn host_ready(&self) -> bool {
        true
    }

    fn ensure_host_window(&self) -> LocalBoxFuture<'_, Result<(), crate::PlatformInitError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// Native window ID mpv should embed into (its `wid` option), or `None`
    /// when mpv creates its own window. A returned ID is positive (`wid=0`
    /// would embed into the desktop). Hosts that return `Some` must have
    /// created the window in [`Self::prepare`] or
    /// [`Self::ensure_host_window`], both of which run first.
    fn embed_wid(&self) -> Option<i64> {
        None
    }

    /// Turns `pump` until it yields Break, which it does when application
    /// startup ends. A `VoWait::Event` turn may block in mpv; a `VoWait::Drain`
    /// turn returns promptly so native main-loop sources can run. Publish
    /// readiness before waking this wait. A backend returns only once the pump
    /// has yielded Break, or fails when it cannot wait on mpv.
    fn run_vo_wait<'a>(
        &'a self,
        pump: &'a mut dyn VoPump,
    ) -> LocalBoxFuture<'a, Result<(), crate::PlatformInitError>> {
        Box::pin(async move {
            while pump.turn(VoWait::Event).await.is_continue() {}
            Ok(())
        })
    }

    /// The host window's logical content size, or `None` when mpv's
    /// `osd-dimensions`, not the OS, is the authority for it here.
    fn logical_content_size(&self) -> Option<crate::geometry::LogicalSize>;

    /// Sever host↔mpv links that could deadlock teardown. Called
    /// immediately before CEF teardown.
    fn detach(&self) {}
}

/// All-default host for backends where mpv needs nothing from the
/// platform (macOS: mpv owns its window outright).
pub struct DefaultMpvHost;

impl MpvHost for DefaultMpvHost {
    // mpv's own window: `osd-dimensions` is the authority for its size
    fn logical_content_size(&self) -> Option<crate::geometry::LogicalSize> {
        None
    }
}
