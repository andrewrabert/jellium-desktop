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

use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::{oneshot, watch};

use actor::{Actor, Channel};
use jfn_platform_abi::{
    LivePlatform, PlatformError, PlatformLease, SurfaceHandle, SurfaceSize, WindowState,
    WindowStateError,
};

pub use actor::{LoopStartError, RenderThreadPanicked, ShellHandle};

/// Application policy injected by the process composition root.
#[derive(Clone)]
pub struct ApplicationActions {
    pub open_menu: Arc<
        dyn Fn(
                jfn_platform_abi::WindowPoint,
                jfn_platform_abi::WindowBasis,
                bool,
            ) -> Result<(), jfn_platform_abi::MenuOpenError>
            + Send
            + Sync,
    >,
}

pub struct Application {
    pub metadata: metadata::ApplicationMetadata,
    pub actions: ApplicationActions,
    pub theme_color: watch::Receiver<jfn_color::Rgb>,
    pub connect_screen: watch::Sender<crate::theme_color::ConnectScreen>,
    pub chrome: watch::Receiver<state::ChromeInputs>,
    pub router: Arc<jfn_input::Router>,
    pub window_changes: jfn_platform_abi::WindowChanges,
    pub settings: jfn_config::CurrentSettings,
    pub directories: jfn_paths::Directories,
    pub fonts: Fonts,
}

/// Owns its surface and actor.
///
/// [`Shell::shutdown`] stops the actor and frees the surface. Drop cannot wait:
/// it requests the stop and pins the platform lease, as any unconfirmed
/// termination does, instead of allowing native destruction.
#[must_use = "the shell owns a render thread and native surface"]
pub struct Shell {
    phase: ShellPhase,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

enum ShellPhase {
    Attached(Attachment),
    Closed,
}

struct Attachment {
    actor: Actor,
    surface: Arc<Mutex<OverlaySurface>>,
    subscriptions: Subscriptions,
    platform: PlatformLease,
}

enum OverlaySurface {
    Allocated(SurfaceHandle),
    Freed,
}

impl OverlaySurface {
    fn free(&mut self, platform: &PlatformLease) -> Result<(), jfn_platform_abi::DetachError> {
        match std::mem::replace(self, Self::Freed) {
            Self::Allocated(surface) => platform.platform().free_surface(surface),
            Self::Freed => Ok(()),
        }
    }
}

struct Subscriptions {
    _window: jfn_platform_abi::WindowSubscription,
    _refresh: jfn_gpu_paint::refresh::Subscription,
}

#[must_use = "the application must choose how to handle renderer readiness"]
pub struct Readiness(oneshot::Receiver<Result<(), LoopStartError>>);
impl Readiness {
    /// Waits for the renderer to report that it can present, or for `canceled`.
    ///
    /// # Errors
    ///
    /// Returns a [`ReadinessError`] when the renderer failed to start, its
    /// thread ended without a report, or `canceled` came first.
    pub async fn wait(
        self,
        platform: &jfn_platform_abi::PlatformRuntime,
        canceled: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), ReadinessError> {
        let outcome = Arc::new(Mutex::new(Err(ReadinessError::Unreported)));
        let reported = Arc::clone(&outcome);
        platform
            .platform()
            .run_blocking(Box::pin(async move {
                let readiness = tokio::select! {
                    biased;
                    report = self.0 => match report {
                        Ok(started) => started.map_err(ReadinessError::Renderer),
                        Err(_closed) => Err(ReadinessError::Unreported),
                    },
                    () = canceled => Err(ReadinessError::Canceled),
                };
                *reported.lock() = readiness;
            }))
            .await
            .map_err(ReadinessError::Worker)?;
        std::mem::replace(&mut *outcome.lock(), Ok(()))
    }
}
#[derive(Debug, thiserror::Error)]
pub enum ReadinessError {
    #[error(transparent)]
    Worker(jfn_platform_abi::BlockingError),
    #[error("shell renderer: {0}")]
    Renderer(LoopStartError),
    #[error("the shell render thread ended without reporting readiness")]
    Unreported,
    #[error("startup canceled by a shutdown request")]
    Canceled,
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("shell surface allocation: {0}")]
    SurfaceAllocation(#[from] jfn_platform_abi::AllocError),
    #[error("shell titlebar: {0}")]
    Titlebar(#[from] PlatformError),
    #[error("shell input: {0}")]
    Input(#[from] jfn_input::ConsumerInstalled),
    #[error("shell thread could not start: {0}")]
    Thread(#[from] std::io::Error),
    #[error("{cause}; shell overlay surface not released: {surface}")]
    Unreleased {
        cause: Box<Self>,
        surface: jfn_platform_abi::DetachError,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ShellShutdownError {
    #[error("shell termination unconfirmed: {0}")]
    Unterminated(jfn_platform_abi::BlockingError),
    #[error(transparent)]
    RenderThread(#[from] RenderThreadPanicked),
    #[error("shell overlay surface: {0}")]
    Surface(#[from] jfn_platform_abi::DetachError),
    #[error("{thread}; shell overlay surface: {surface}")]
    RenderThreadAndSurface {
        thread: RenderThreadPanicked,
        surface: jfn_platform_abi::DetachError,
    },
}

pub(crate) fn publish_no_overlay(platform: &PlatformLease, router: &jfn_input::Router) {
    if let Err(error) = platform.platform().set_titlebar_present(false) {
        platform.failed(error);
    }
    router.publish_shell_state(state::shell_state(state::ChromeInputs::default(), false));
}

/// Allocates the shell overlay surface and claims it for direct presentation.
///
/// It also installs the shell input sink and spawns the render actor, which
/// draws on `gpu`,
/// the process's GPU device.
///
/// Returns ownership of the actor and surface, or a synchronous startup failure.
/// The returned readiness receiver reports renderer startup independently of
/// surface and thread acquisition. The application chooses its failure policy.
/// Must run after `Platform::init` and before `CefInitialize`.
///
/// # Errors
///
/// Returns a [`StartError`] when the surface, the input sink or the render
/// actor cannot be set up.
pub fn shell_start(
    platform: &jfn_platform_abi::PlatformRuntime,
    gpu: Arc<jfn_gpu_paint::Surfaces>,
    channel: Channel,
    application: Application,
) -> Result<(Shell, Readiness), StartError> {
    let lease = platform.lease();
    let allocated = lease
        .platform()
        .alloc_shell_overlay()
        .inspect_err(|_| publish_no_overlay(&lease, &application.router))?;
    let surface = Arc::new(Mutex::new(OverlaySurface::Allocated(allocated)));
    let attached = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        attach(allocated, &surface, platform, gpu, channel, application)
    }));
    match attached {
        Ok(Ok(started)) => Ok(started),
        Ok(Err(cause)) => {
            let freed = surface.lock().free(&lease);
            match freed {
                Ok(()) => Err(cause),
                Err(surface) => Err(StartError::Unreleased {
                    cause: Box::new(cause),
                    surface,
                }),
            }
        }
        Err(panic) => {
            let freed = surface.lock().free(&lease);
            if let Err(error) = freed {
                lease.failed(PlatformError::new("shell overlay surface", error));
            }
            std::panic::resume_unwind(panic)
        }
    }
}

fn attach(
    allocated: SurfaceHandle,
    surface: &Arc<Mutex<OverlaySurface>>,
    platform: &jfn_platform_abi::PlatformRuntime,
    gpu: Arc<jfn_gpu_paint::Surfaces>,
    channel: Channel,
    application: Application,
) -> Result<(Shell, Readiness), StartError> {
    let plat = platform.platform();
    let shell = channel.handle();

    // Declares that we present to it ourselves: from here the backend attaches
    // no buffer, grabs no input, and drops every present for this surface.
    let _claimed = plat.surface_window_target(allocated);

    plat.set_titlebar_present(true)?;
    application
        .router
        .install_shell(Box::new(router_sink::ShellSink::new(
            shell.clone(),
            platform.live().clone(),
        )))?;

    let refresh = gpu.refresh().subscribe({
        let frame_requested = shell.frame_requested();
        move || frame_requested.notify_one()
    });
    let window = application.window_changes.subscribe({
        let surface = Arc::clone(surface);
        let window_tx = shell.window();
        let live = platform.live().clone();
        move || follow_window(&surface, &window_tx, &live)
    });
    follow_window(surface, &shell.window(), platform.live());

    let (ready_tx, ready_rx) = oneshot::channel();
    let actor = Actor::spawn(
        allocated,
        channel,
        gpu,
        application,
        platform.lease(),
        ready_tx,
    )?;
    Ok((
        Shell {
            phase: ShellPhase::Attached(Attachment {
                actor,
                surface: Arc::clone(surface),
                subscriptions: Subscriptions {
                    _window: window,
                    _refresh: refresh,
                },
                platform: platform.lease(),
            }),
            _thread: std::marker::PhantomData,
        },
        Readiness(ready_rx),
    ))
}

impl Shell {
    /// Stops the render actor and releases the shell surface.
    ///
    /// # Errors
    ///
    /// Returns a [`ShellShutdownError`] when the render actor or the surface
    /// release fails.
    pub async fn shutdown(mut self) -> Result<(), ShellShutdownError> {
        let Attachment {
            actor,
            surface,
            subscriptions,
            platform,
        } = match std::mem::replace(&mut self.phase, ShellPhase::Closed) {
            ShellPhase::Attached(attachment) => attachment,
            ShellPhase::Closed => return Ok(()),
        };
        drop(subscriptions);
        let outcome = Arc::new(Mutex::new(Err(RenderThreadPanicked)));
        let ended = Arc::clone(&outcome);
        let joined = platform
            .platform()
            .run_blocking(Box::pin(async move {
                let thread = actor.join().await;
                *ended.lock() = thread;
            }))
            .await;
        if let Err(error) = joined {
            platform.abandon();
            return Err(ShellShutdownError::Unterminated(error));
        }
        let thread = *outcome.lock();
        let freed = surface.lock().free(&platform);
        match (thread, freed) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(thread), Ok(())) => Err(thread.into()),
            (Ok(()), Err(surface)) => Err(surface.into()),
            (Err(thread), Err(surface)) => {
                Err(ShellShutdownError::RenderThreadAndSurface { thread, surface })
            }
        }
    }
}
impl Drop for Shell {
    fn drop(&mut self) {
        if let ShellPhase::Attached(Attachment {
            actor,
            subscriptions,
            platform,
            ..
        }) = std::mem::replace(&mut self.phase, ShellPhase::Closed)
        {
            drop(subscriptions);
            drop(actor);
            // Nothing here confirms the render thread ended.
            platform.failed(PlatformError::new(
                "shell overlay",
                "it was dropped without confirming that its render thread ended",
            ));
            platform.abandon();
        }
    }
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
    worker: std::thread::JoinHandle<()>,
    fonts: Fonts,
}
#[derive(Debug, thiserror::Error)]
pub enum FontWarmupError {
    #[error("font warmup worker could not start: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("font warmup worker panicked")]
    Panicked,
}
impl FontWarmup {
    /// # Errors
    ///
    /// Returns a [`FontWarmupError`] when the worker could not start.
    pub fn start() -> Result<Self, FontWarmupError> {
        let (progress, fonts) = watch::channel(FontScan::Running);
        let worker = std::thread::Builder::new()
            .name("jfn-shell-fonts".to_owned())
            .spawn(move || {
                fonts::warm(FONT);
                progress.send_replace(FontScan::Finished);
            })?;
        Ok(Self {
            worker,
            fonts: Fonts(fonts),
        })
    }

    #[must_use]
    pub fn fonts(&self) -> Fonts {
        self.fonts.clone()
    }

    /// Waits for the font warmup worker to finish.
    ///
    /// # Errors
    ///
    /// Returns a [`FontWarmupError`] when the worker panicked.
    pub fn join(self) -> Result<(), FontWarmupError> {
        self.worker.join().map_err(|_| FontWarmupError::Panicked)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FontScan {
    Running,
    Finished,
}

#[derive(Clone)]
pub struct Fonts(watch::Receiver<FontScan>);

impl Fonts {
    /// Waits until the bundled font is in the global font database.
    ///
    /// # Errors
    ///
    /// Returns a [`FontWarmupError`] when the worker panicked.
    pub async fn ready(&mut self) -> Result<(), FontWarmupError> {
        match self.0.wait_for(|scan| *scan == FontScan::Finished).await {
            Ok(_finished) => Ok(()),
            Err(_closed) => Err(FontWarmupError::Panicked),
        }
    }
}

const FONT: &[u8] = include_bytes!("assets/NotoSans-Regular.ttf");

fn follow_window(
    surface: &Mutex<OverlaySurface>,
    window_tx: &watch::Sender<Option<WindowState>>,
    live: &LivePlatform,
) {
    let overlay = surface.lock();
    let OverlaySurface::Allocated(surface) = &*overlay else {
        return;
    };
    let Some(lease) = live.lease() else {
        return;
    };
    let plat = lease.platform();
    match plat.window_owner().source().window_state() {
        Ok(window) => {
            window_tx.send_replace(Some(window));
            plat.surface_resize(
                *surface,
                SurfaceSize {
                    extent: window.extent,
                },
            );
        }
        Err(
            WindowStateError::NoWindow
            | WindowStateError::WebOffsetUnstated
            | WindowStateError::NoPlatform,
        ) => {}
        Err(error) => lease.failed(PlatformError::new("shell: window state", error)),
    }
    drop(overlay);
}

#[cfg(test)]
mod font_tests {
    use super::*;
    #[test]
    fn warmup_unwind_releases_waiter_with_failure() {
        let (progress, fonts) = watch::channel(FontScan::Running);
        let warmup = FontWarmup {
            worker: std::thread::spawn(move || {
                let _progress = progress;
                std::panic::resume_unwind(Box::new("injected font failure"));
            }),
            fonts: Fonts(fonts),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert!(matches!(
            rt.block_on(warmup.fonts().ready()),
            Err(FontWarmupError::Panicked)
        ));
        assert!(matches!(warmup.join(), Err(FontWarmupError::Panicked)));
    }
    #[test]
    fn warmup_success_publishes_readiness() {
        let warmup = FontWarmup::start().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        assert!(matches!(rt.block_on(warmup.fonts().ready()), Ok(())));
        assert!(matches!(warmup.join(), Ok(())));
    }
}
