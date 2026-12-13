//! The shell overlay: one app-drawn surface hosting the connect screen, the
//! about panel and the titlebar.
//!
//! It is allocated once at boot, before CEF exists, and freed once at
//! shutdown; between the two only its visibility changes. jellyfin-web is the
//! only CEF layer left in the process.

#![deny(clippy::let_underscore_must_use)]

pub mod about;
pub mod actor;
pub mod chrome;
pub mod connect;
mod controls;
pub mod field;
pub mod fields;
mod fonts;
pub mod key;
pub mod lang;
pub mod logo;
pub mod menu;
pub mod metadata;
pub mod modal;
pub mod paint;
pub mod router_sink;
pub mod settings;
pub mod settings_overlay;
pub mod spinner;
pub mod state;
pub mod theme;

use std::sync::OnceLock;

use parking_lot::Mutex;
use tokio::sync::{oneshot, watch};

use actor::{Actor, Channel, Work};
use jfn_platform_abi::{
    Plane, SurfaceHandle, SurfacePlacement, SurfaceSize, Visibility, WindowStateError,
};

/// Application policy injected by the process composition root.
#[derive(Clone, Copy)]
pub struct ApplicationActions {
    pub open_menu: fn(
        jfn_platform_abi::WindowPoint,
        jfn_platform_abi::WindowBasis,
        bool,
    ) -> Result<(), jfn_platform_abi::MenuOpenError>,
}

/// Owns its surface and actor.
///
/// [`Shell::shutdown`] stops the actor within a
/// bound and frees the surface. Drop cannot wait: it requests the stop and
/// pins the platform lease, as any unconfirmed termination does, instead of
/// allowing native destruction.
#[must_use = "the shell owns a render thread and native surface"]
pub struct Shell {
    actor: Option<Actor>,
    surface: SurfaceHandle,
    platform: Option<jfn_platform_abi::PlatformLease>,
    subscriptions: Option<Subscriptions>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}
struct Subscriptions {
    _window: jfn_platform_abi::WindowSubscription,
    _refresh: jfn_gpu_paint::refresh::Subscription,
}
pub use actor::{JoinOutcome as ShutdownOutcome, LoopStartError};

/// One-shot evidence that the renderer can present. Waiting is bounded because
/// native target acquisition can require an event loop that has not started yet.
#[must_use = "the application must choose how to handle renderer readiness"]
pub struct Readiness(oneshot::Receiver<Result<(), LoopStartError>>);
impl Readiness {
    /// Waits, at most `timeout`, for the renderer to report that it can present.
    ///
    /// # Errors
    ///
    /// Returns a [`ReadinessError`] when the renderer failed to start, the
    /// report channel closed, or the timeout elapsed.
    pub async fn wait(
        self,
        platform: &jfn_platform_abi::PlatformRuntime,
        timeout: std::time::Duration,
    ) -> Result<(), ReadinessError> {
        use tokio::sync::oneshot::error::TryRecvError;
        let (sender, mut receiver) = oneshot::channel();
        let ready = self.0;
        platform
            .platform()
            .run_blocking(Box::pin(async move {
                let result = match tokio::time::timeout(timeout, ready).await {
                    Ok(Ok(result)) => result.map_err(ReadinessError::Renderer),
                    Ok(Err(_closed)) => Err(ReadinessError::Receive(TryRecvError::Closed)),
                    Err(_elapsed) => Err(ReadinessError::Receive(TryRecvError::Empty)),
                };
                drop(sender.send(result));
            }))
            .await
            .map_err(ReadinessError::Worker)?;
        receiver.try_recv().map_err(ReadinessError::Receive)?
    }
}
#[derive(Debug, thiserror::Error)]
pub enum ReadinessError {
    #[error(transparent)]
    Worker(jfn_platform_abi::BlockingError),
    #[error("shell renderer: {0}")]
    Renderer(LoopStartError),
    /// `Empty`: no reply before the timeout. `Closed`: the replier is gone.
    #[error("shell readiness: {0}")]
    Receive(oneshot::error::TryRecvError),
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("shell surface allocation failed")]
    SurfaceAllocation,
    #[error("shell receiver has already been claimed")]
    ReceiverUnavailable,
    #[error("shell startup has already been claimed")]
    StartupAlreadyClaimed,
    #[error("shell thread could not start: {0}")]
    Thread(#[from] std::io::Error),
    #[error("shell overlay stacking: {0}")]
    Stack(#[from] jfn_platform_abi::StackError),
}

#[derive(Debug, thiserror::Error)]
pub enum ShellShutdownError {
    #[error("shell termination unconfirmed: {0:?}")]
    Unterminated(ShutdownOutcome),
    #[error("shell overlay unstacking: {0}")]
    Unstacked(#[from] jfn_platform_abi::StackError),
    #[error("shell overlay surface: {0}")]
    Surface(#[from] jfn_platform_abi::DetachError),
}
/// The actor's sender, created before any thread exists, so work posted before
/// the render thread starts is delivered when it does.
static CHANNEL: OnceLock<Channel> = OnceLock::new();
static SURFACE: Mutex<Option<SurfaceHandle>> = Mutex::new(None);
/// Set once the bundled font is in the global font database; [`wait_fonts_ready`]
/// waits on it.
static FONTS_READY: OnceLock<watch::Sender<Option<Result<(), FontWarmupError>>>> = OnceLock::new();

fn fonts_ready() -> &'static watch::Sender<Option<Result<(), FontWarmupError>>> {
    FONTS_READY.get_or_init(|| watch::channel(None).0)
}

pub(crate) fn publish_no_overlay() {
    let Some(lease) = jfn_platform_abi::try_lease() else {
        return;
    };
    lease.platform().set_titlebar_present(false);
    jfn_input::publish_shell_state(crate::shell::state::shell_state(
        crate::shell::state::ChromeInputs::default(),
        false,
    ));
}

/// Allocates the shell overlay surface and claims it for direct presentation.
///
/// It also installs the shell input sink, the about handler and the
/// decorations listener, and spawns the render actor, which draws on `gpu`,
/// the process's GPU device.
///
/// Returns ownership of the actor and surface, or a synchronous startup failure.
/// The returned readiness receiver reports renderer startup independently of
/// surface and thread acquisition. The application chooses its failure policy.
/// Must run after `Platform::init` and before `CefInitialize`.
///
/// # Errors
///
/// Returns a [`StartError`] when startup was already claimed or the surface,
/// the input sink or the render actor cannot be set up.
pub async fn shell_start(
    platform: &jfn_platform_abi::PlatformRuntime,
    gpu: std::sync::Arc<jfn_gpu_paint::Surfaces>,
    metadata: metadata::ApplicationMetadata,
    actions: ApplicationActions,
) -> Result<(Shell, Readiness), StartError> {
    static CLAIMED: OnceLock<()> = OnceLock::new();
    CLAIMED
        .set(())
        .map_err(|()| StartError::StartupAlreadyClaimed)?;

    let plat = platform.platform();
    let surface = plat.alloc_surface(Visibility::Hidden, SurfacePlacement::Window);
    if surface == SurfaceHandle::NONE {
        publish_no_overlay();
        return Err(StartError::SurfaceAllocation);
    }
    let mut shell = Shell {
        actor: None,
        surface,
        platform: Some(platform.lease()),
        subscriptions: None,
        _thread: std::marker::PhantomData,
    };
    // The shell's teardown waits, so it is awaited here on every path that
    // does not hand the shell to the caller, an unwinding one included.
    let attached = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        attach(&mut shell, platform, gpu, metadata, actions)
    }));
    let failed = match attached {
        Ok(Ok(readiness)) => return Ok((shell, readiness)),
        Ok(Err(error)) => Ok(error),
        Err(panic) => Err(panic),
    };
    if let Err(error) = shell.shutdown().await {
        tracing::error!("shell drop: {error}");
    }
    match failed {
        Ok(error) => Err(error),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// The part of [`shell_start`] that runs once the shell owns its surface.
fn attach(
    shell: &mut Shell,
    platform: &jfn_platform_abi::PlatformRuntime,
    gpu: std::sync::Arc<jfn_gpu_paint::Surfaces>,
    metadata: metadata::ApplicationMetadata,
    actions: ApplicationActions,
) -> Result<Readiness, StartError> {
    let plat = platform.platform();
    let surface = shell.surface;
    jfn_platform_abi::stack::occupy(Plane::ShellOverlay, surface)?;
    *SURFACE.lock() = Some(surface);

    // Declares that we present to it ourselves: from here the backend attaches
    // no buffer, grabs no input, and drops every present for this surface.
    let _claimed = plat.surface_window_target(surface);

    plat.set_titlebar_present(true);

    let (ready_tx, ready_rx) = oneshot::channel();
    shell.actor = Some(Actor::spawn(
        surface,
        CHANNEL.get_or_init(Channel::new),
        gpu,
        metadata,
        actions,
        platform.lease(),
        ready_tx,
    )?);

    let refresh = jfn_gpu_paint::refresh::subscribe(refresh_changed);
    jfn_input::install_shell(Box::new(router_sink::ShellSink));
    chrome::set_listener(Box::new(|inputs| post(Work::Chrome(inputs))));
    jfn_playback::chrome::subscribe_chrome(push_playback_chrome);
    jfn_color::theme::jfn_theme_color_subscribe(|rgb| {
        post(Work::ChromeBackground(theme::from_rgb(rgb)));
    });
    let window = jfn_platform_abi::subscribe_window_changed(push_window_state);
    push_window_state();
    push_playback_chrome();

    shell.subscriptions = Some(Subscriptions {
        _window: window,
        _refresh: refresh,
    });
    Ok(Readiness(ready_rx))
}

impl Shell {
    /// Stops the render actor and releases the shell surface.
    ///
    /// # Errors
    ///
    /// Returns a [`ShellShutdownError`] when the render actor or the surface
    /// release fails.
    pub async fn shutdown(mut self) -> Result<(), ShellShutdownError> {
        let Some(platform) = self.close() else {
            return Ok(());
        };
        let result = if let Some(actor) = self.actor.take() {
            let (sender, mut receiver) = oneshot::channel();
            let joined = platform
                .platform()
                .run_blocking(Box::pin(async move {
                    let _delivery = sender.send(actor.join().await);
                }))
                .await;
            if let Err(error) = joined {
                tracing::error!("shell shutdown: {error}");
                error.abandon();
            }
            receiver
                .try_recv()
                .unwrap_or(ShutdownOutcome::JoinerUnavailable)
        } else {
            ShutdownOutcome::Terminated
        };
        if !result.terminated() {
            let _ = Box::leak(Box::new(platform));
            return Err(ShellShutdownError::Unterminated(result));
        }
        let unstacked = jfn_platform_abi::stack::vacate(Plane::ShellOverlay);
        let freed = platform.platform().free_surface(self.surface);
        // One error is returned; the second of two is reported here.
        if let (Err(_), Err(freed)) = (&unstacked, &freed) {
            tracing::error!("shell shutdown: {freed}");
        }
        unstacked?;
        Ok(freed?)
    }

    /// Detaches the shell from the process; `None` once it already is.
    fn close(&mut self) -> Option<jfn_platform_abi::PlatformLease> {
        let platform = self.platform.take()?;
        CLOSED.store(true, std::sync::atomic::Ordering::Release);
        self.subscriptions.take();
        // Serialize with any window callback that already obtained the surface.
        *SURFACE.lock() = None;
        Some(platform)
    }
}
impl Drop for Shell {
    fn drop(&mut self) {
        let Some(platform) = self.close() else {
            return;
        };
        if let Some(actor) = self.actor.take() {
            actor.post(Work::Shutdown);
        }
        // Nothing here confirms the render thread ended.
        let _ = Box::leak(Box::new(platform));
        tracing::error!("shell drop: termination unconfirmed");
    }
}

static CLOSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn shell_surface() -> SurfaceHandle {
    SURFACE.lock().unwrap_or(SurfaceHandle::NONE)
}

/// Loads the bundled font into the process font system on its own thread, so
/// the scan overlaps mpv bring-up instead of gating first paint.
///
/// The handle is joined before `CefInitialize`: fontdb's directory walk must
/// not run while Chromium is manipulating process file descriptors.
///
/// This is the only place in the process that builds the font system before a
/// frame is drawn; the shell overlay's own text resolves through
/// [`theme::FONT`], so no glyph the overlay draws depends on the scan's result.
#[must_use = "font warmup must finish before CEF initialization"]
pub struct FontWarmup {
    worker: Option<std::thread::JoinHandle<()>>,
    spawn_failed: bool,
}
#[derive(Clone, Copy, Debug, thiserror::Error)]
pub enum FontWarmupError {
    #[error("font warmup worker could not start")]
    Spawn,
    #[error("font warmup worker panicked")]
    Panicked,
}
impl FontWarmup {
    /// Waits for the font warmup worker to finish.
    ///
    /// # Errors
    ///
    /// Returns a [`FontWarmupError`] when the worker could not start or panicked.
    pub fn join(mut self) -> Result<(), FontWarmupError> {
        self.finish()
    }
    fn finish(&mut self) -> Result<(), FontWarmupError> {
        if self.spawn_failed {
            return Err(FontWarmupError::Spawn);
        }
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| FontWarmupError::Panicked)?;
        }
        Ok(())
    }
}
impl Drop for FontWarmup {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            tracing::error!("{error}");
        }
    }
}

/// The completion guard releases font waiters during both ordinary return and
/// unwinding. A failed scan never masquerades as successful font readiness.
fn warm_fonts_with(warm: impl FnOnce(), complete: impl FnOnce(Result<(), FontWarmupError>)) {
    struct Completion<F: FnOnce(Result<(), FontWarmupError>)> {
        callback: Option<F>,
        success: bool,
    }
    impl<F: FnOnce(Result<(), FontWarmupError>)> Drop for Completion<F> {
        fn drop(&mut self) {
            if let Some(callback) = self.callback.take() {
                callback(if self.success {
                    Ok(())
                } else {
                    Err(FontWarmupError::Panicked)
                });
            }
        }
    }
    let mut completion = Completion {
        callback: Some(complete),
        success: false,
    };
    warm();
    completion.success = true;
}

pub fn shell_warm_fonts() -> FontWarmup {
    match std::thread::Builder::new()
        .name("jfn-shell-fonts".to_owned())
        .spawn(|| warm_fonts_with(|| fonts::warm(FONT), signal_fonts_ready))
    {
        Ok(worker) => FontWarmup {
            worker: Some(worker),
            spawn_failed: false,
        },
        Err(error) => {
            tracing::error!("font warmup spawn: {error}");
            signal_fonts_ready(Err(FontWarmupError::Spawn));
            FontWarmup {
                worker: None,
                spawn_failed: true,
            }
        }
    }
}

/// Waits until font warmup has finished.
///
/// # Errors
///
/// Returns a [`FontWarmupError`] when the worker could not start or panicked.
pub async fn wait_fonts_ready() -> Result<(), FontWarmupError> {
    let mut ready = fonts_ready().subscribe();
    let result = match ready.wait_for(Option::is_some).await {
        Ok(result) => *result,
        Err(_closed) => None,
    };
    result.unwrap_or(Err(FontWarmupError::Panicked))
}
fn signal_fonts_ready(result: Result<(), FontWarmupError>) {
    fonts_ready().send_replace(Some(result));
}

/// Opens the combined overlay on its About tab. Installed as
/// [`jfn_platform_abi::set_about_handler`].
pub fn shell_open_about() {
    post(Work::OpenAbout);
}

/// Opens client settings. Work posted before the render thread starts remains
/// queued in the process-wide shell channel.
pub fn shell_open_client_settings() {
    post(Work::OpenClientSettings);
}

const FONT: &[u8] = include_bytes!("assets/NotoSans-Regular.ttf");

/// Posts `work` to the render actor. Never drops it: an actor that has not
/// started yet finds it queued in the channel it takes at spawn.
pub(crate) fn post(work: Work) {
    if !CLOSED.load(std::sync::atomic::Ordering::Acquire) {
        CHANNEL.get_or_init(Channel::new).post(work);
    }
}

/// Subscribed into the refresh report at [`shell_start`]; wakes the pass, which
/// now has a cadence to animate the spinner on.
fn refresh_changed() {
    post(Work::Redraw);
}

fn push_playback_chrome() {
    let state = jfn_playback::chrome::chrome_state();
    chrome::set_video_active(state.video_active);
    chrome::set_osd_visible(state.osd_visible);
}

fn push_window_state() {
    let surface_guard = SURFACE.lock();
    if CLOSED.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let Some(lease) = jfn_platform_abi::try_lease() else {
        return;
    };
    let plat = lease.platform();
    let window = match plat.window_owner().source().window_state() {
        Ok(window) => window,
        Err(WindowStateError::NoWindow | WindowStateError::WebOffsetUnstated) => return,
        Err(e) => {
            tracing::error!("shell: window state: {e}");
            return;
        }
    };
    let extent = window.extent;
    post(Work::Window {
        extent,
        web_top: window.web_top,
        basis: window.basis,
    });
    let surface = surface_guard.unwrap_or(SurfaceHandle::NONE);
    if surface != SurfaceHandle::NONE {
        plat.surface_resize(surface, SurfaceSize { extent });
    }
}

#[cfg(test)]
mod font_tests {
    use super::*;
    #[test]
    fn warmup_unwind_releases_waiter_with_failure() {
        let (sender, mut receiver) = oneshot::channel();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            warm_fonts_with(
                || std::panic::resume_unwind(Box::new("injected font failure")),
                |result| {
                    assert!(sender.send(result).is_ok());
                },
            );
        }));
        assert!(result.is_err());
        assert!(matches!(
            receiver.try_recv(),
            Ok(Err(FontWarmupError::Panicked))
        ));
    }
    #[test]
    fn warmup_success_publishes_readiness_once() {
        let (sender, mut receiver) = oneshot::channel();
        warm_fonts_with(
            || {},
            |result| {
                assert!(sender.send(result).is_ok());
            },
        );
        assert!(matches!(receiver.try_recv(), Ok(Ok(()))));
        assert!(receiver.try_recv().is_err());
    }
}
