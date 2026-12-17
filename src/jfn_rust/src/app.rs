//! Process entry point. [`jfn_app_main`] owns the full main loop and
//! returns the exit code.

use std::ffi::c_int;
use std::io::Write as _;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

use crate::instance_ipc::jfn::{Request, Response};
use crate::instance_ipc::{Listener, Start, Stream};
use crate::platform_install::PreparedBackend;
use crate::shell::metadata::ApplicationMetadata;
use crate::theme_color::ThemeColor;
use crate::window_geometry::WindowGeometryController;
use clap::Parser;
use jfn_cef::version::CefVersion;
use jfn_cef::{APP_VERSION_FULL, BrowserCef, InitializedCef, LoadedCef, ProcessDispatch};
use jfn_color::Rgb;
use jfn_config::{CurrentSettings, Settings, SettingsWriter};
use jfn_logging::{Category, Console, Level, RunningLog};
use jfn_paths::Directories;
use jfn_platform_abi::{
    DisplayBackend, IdleInhibitLevel, Instance, LivePlatform, MpvScreen, Platform, PlatformError,
    PlatformInitError, WindowChanges, WindowDecorations, WindowGeometry, WindowStateError,
};
use jfn_playback::ingest_driver::{IngestError, IngestionStartError};
use jfn_playback::lifecycle::{Lifecycle, LifecycleEvent};
use jfn_playback::shutdown::Failure;
use jfn_playback::{
    CoordinatorError, CoordinatorHandle, MpvIngestion, PlaybackCoordinator, Shutdown,
};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;

use crate::app_menu::AppMenu;
use crate::cli;
use crate::shell::{self, ShellHandle};
use crate::startup_options::StartupOptions;

#[derive(Debug, thiserror::Error)]
enum RuntimeShutdownError {
    #[error(transparent)]
    Manager(#[from] crate::manager::ManagerError),
    #[error("the shutdown manager task did not run to its end: {0}")]
    ManagerJoin(#[from] tokio::task::JoinError),
}

/// mpv background applied over the user's mpv.conf color for the app's
/// lifetime before the theme rotator takes over.
const STARTUP_BACKGROUND: Rgb = Rgb::from_packed(0x0010_1010);

enum BackgroundCapture {
    Pending,
    Applying { user_video_bg: Rgb },
    Applied { user_video_bg: Rgb },
}

struct ReadyBoot {
    user_video_bg: Rgb,
}

#[derive(Debug, thiserror::Error)]
enum BootError {
    #[error("startup canceled by a shutdown request")]
    Canceled,
    #[error("mpv terminated before its window became ready")]
    MpvTerminated,
    #[error("mpv event during startup: {0}")]
    Ingest(#[from] IngestError),
    #[error("mpv during startup: {0}")]
    Mpv(#[from] jfn_mpv::Error),
    #[error("mpv during startup: {0}")]
    Read(#[from] jfn_mpv::ReadError),
    #[error(transparent)]
    BackgroundColor(#[from] jfn_mpv::api::BackgroundColorError),
    #[error("waiting for the mpv window: {0}")]
    Window(#[from] PlatformInitError),
    #[error("window state during startup: {0}")]
    WindowState(#[from] WindowStateError),
}

impl BootError {
    const fn exit_code(&self) -> c_int {
        if matches!(self, Self::Canceled) {
            EXIT_SUCCESS
        } else {
            EXIT_FAILURE
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum LaunchError {
    #[cfg(not(target_os = "linux"))]
    #[error("platform startup: {0}")]
    Platform(#[from] PlatformInitError),
    #[error("CEF startup: {0}")]
    Cef(#[from] jfn_cef::LoadError),
    #[error("version output: {0}")]
    VersionOutput(#[source] std::io::Error),
    #[error(transparent)]
    VersionInfo(#[from] jfn_mpv::probe::VersionInfoError),
    #[error(transparent)]
    Settings(#[from] jfn_config::SettingsError),
    #[error(transparent)]
    Options(#[from] crate::startup_options::StartupOptionsError),
    #[error("logging: {0}")]
    Logging(#[from] jfn_logging::LogInitError),
}

#[derive(Debug, thiserror::Error)]
enum StartupError {
    #[error(transparent)]
    Fonts(#[from] shell::FontWarmupError),
    #[error("boot geometry: {0}")]
    BootGeometry(#[from] crate::window_geometry::BootGeometryError),
    #[error("GPU device: {0}")]
    Gpu(#[from] jfn_gpu_paint::SurfaceLost),
    #[error(transparent)]
    MpvEnvironment(PlatformInitError),
    #[error("host window: {0}")]
    HostWindow(#[source] PlatformInitError),
    #[error(transparent)]
    MpvInit(#[from] jfn_mpv::boot::BootError),
    #[error(transparent)]
    Settings(#[from] jfn_config::SettingsError),
    #[error("startup invariant violated: the playback coordinator outlives startup")]
    PlaybackMissing,
    #[error("startup invariant violated: overlay acquisition requires initialized CEF")]
    CefMissing,
    #[error("shell overlay unavailable: {0}")]
    Shell(#[from] shell::StartError),
    #[error(transparent)]
    Cef(#[from] jfn_cef::InitError),
    #[error(transparent)]
    MpvWindow(#[from] BootError),
    #[error("shell startup: {0}")]
    ShellReadiness(#[from] shell::ReadinessError),
    #[error("mpv versions: {0}")]
    MpvVersions(#[from] jfn_mpv::ReadError),
    #[error("titlebar theme color: {0}")]
    ThemeColor(#[source] PlatformError),
    #[error("device profile: {0}")]
    DeviceProfile(#[from] DeviceProfileError),
    #[error("display refresh rate: {0}")]
    DisplayRefreshRate(#[source] jfn_mpv::Error),
    #[error("[FLOW] mpv size reconcile: {0}")]
    MpvSize(#[from] MpvReconcileError),
    #[error("playback coordinator: {0}")]
    PlaybackCoordinator(#[source] std::io::Error),
    #[error("window mode reconcile: {0}")]
    WindowMode(#[from] jfn_playback::ingest_driver::WindowModeError),
    #[error("overlay startup: {0}")]
    WebOverlay(#[from] jfn_cef::web_overlay::OverlayStartError),
    #[error(transparent)]
    Manager(#[from] crate::manager::ManagerError),
}

impl StartupError {
    fn report(&self) -> c_int {
        let code = match self {
            Self::MpvWindow(error) => error.exit_code(),
            _ => EXIT_FAILURE,
        };
        if code == EXIT_SUCCESS {
            tracing::info!(target: "Main", "{self}");
        } else {
            tracing::error!(target: "Main", "{self}");
        }
        code
    }
}

/// What `CefInitialize` was given.
struct CefInit {
    runtime: InitializedCef,
    /// Whether CEF composites through shared textures.
    shared_textures: bool,
}

const EXIT_SUCCESS: c_int = 0;
const EXIT_FAILURE: c_int = 1;

pub(crate) const DEFAULT_LOG_FILTER: &str = "info";

fn init_logging(
    log_file: Option<&Path>,
    log_level: &str,
    version: &CefVersion,
    shutdown: Shutdown,
) -> Result<RunningLog, jfn_logging::LogInitError> {
    let filter = if log_level.is_empty() {
        DEFAULT_LOG_FILTER
    } else {
        log_level
    };
    let log = RunningLog::start(log_file, filter, move |error| {
        shutdown.fail_log(PlatformError::new("logging", error));
    })?;

    tracing::info!(target: "Main", "jellium-desktop {APP_VERSION_FULL}");
    tracing::info!(target: "Main", "CEF {}", version);
    if let Some(log_file) = log_file {
        tracing::info!(target: "Main", "Log file: {}", log_file.display());
    }
    Ok(log)
}

fn log_mpv_versions(mpv: &jfn_mpv::Handle) -> Result<(), jfn_mpv::ReadError> {
    for prop in ["mpv-version", "ffmpeg-version"] {
        let version = mpv.get_property_string(prop)?;
        tracing::info!(target: "Main", "{prop} {version}");
    }
    Ok(())
}

async fn setup_mpv_environment(
    backend: &dyn Platform,
    gpu: &jfn_gpu_paint::Surfaces,
    directories: &Directories,
    decorations: Option<WindowDecorations>,
) -> Result<(), jfn_platform_abi::PlatformInitError> {
    let mpv_home = directories
        .mpv_home()
        .map_err(|e| jfn_platform_abi::PlatformInitError::backend("mpv config directory", e))?;
    unsafe {
        std::env::set_var("MPV_HOME", &mpv_home);
    }

    backend.mpv_host().prepare(decorations, gpu).await
}

/// The boot wait's state: one turn drains mpv's queue into it.
struct BootPump {
    mpv: Arc<jfn_mpv::Handle>,
    backend: &'static dyn Platform,
    boot: BackgroundCapture,
    playback: CoordinatorHandle,
    outcome: Result<ReadyBoot, BootError>,
}
impl BootPump {
    async fn drain(&mut self, wait: jfn_platform_abi::VoWait) -> std::ops::ControlFlow<()> {
        use std::ops::ControlFlow::{Break, Continue};
        self.outcome = match self.advance(wait).await {
            Ok(Some(ready)) => Ok(ready),
            Ok(None) => return Continue(()),
            Err(error) => Err(error),
        };
        Break(())
    }

    async fn advance(
        &mut self,
        wait: jfn_platform_abi::VoWait,
    ) -> Result<Option<ReadyBoot>, BootError> {
        if self.playback.shutdown().is_requested() {
            return Err(BootError::Canceled);
        }
        loop {
            let event = self.mpv.wait_event_owned(jfn_mpv::api::NO_WAIT)?;
            match self.consume(event).await? {
                BootEvent::Idle => break,
                BootEvent::Consumed => {}
            }
        }
        if let Some(ready) = boot_progress(self.backend, &self.boot)? {
            return Ok(Some(ready));
        }
        if wait == jfn_platform_abi::VoWait::Event {
            let event = self.mpv.wait_event_owned(jfn_mpv::api::WAIT_FOREVER)?;
            self.consume(event).await?;
        }
        Ok(None)
    }

    /// Handles one mpv event during boot.
    async fn consume(&mut self, event: jfn_mpv::api::WaitEvent) -> Result<BootEvent, BootError> {
        match event {
            jfn_mpv::api::WaitEvent::None => return Ok(BootEvent::Idle),
            jfn_mpv::api::WaitEvent::LogMessage(m) => jfn_mpv::forward_log_to_tracing(&m),
            jfn_mpv::api::WaitEvent::Event(
                jfn_mpv::Event::Shutdown | jfn_mpv::Event::EndFile(_),
            ) => {
                return Err(BootError::MpvTerminated);
            }
            jfn_mpv::api::WaitEvent::Event(jfn_mpv::Event::GetPropertyReply {
                reply: jfn_mpv::api::BACKGROUND_COLOR_REPLY,
                error,
                ref value,
                ..
            }) => {
                let user_video_bg = jfn_mpv::api::background_color_from_reply(error, value)?;
                self.mpv.set_startup_background_color(STARTUP_BACKGROUND)?;
                self.boot = BackgroundCapture::Applying { user_video_bg };
            }
            jfn_mpv::api::WaitEvent::Event(jfn_mpv::Event::SetPropertyReply {
                reply: jfn_mpv::api::STARTUP_BACKGROUND_SET_REPLY,
                error,
            }) => {
                jfn_mpv::check(error)?;
                if let BackgroundCapture::Applying { user_video_bg } = self.boot {
                    self.boot = BackgroundCapture::Applied { user_video_bg };
                }
            }
            jfn_mpv::api::WaitEvent::Event(event) => {
                let flow = self.playback.ingest_mpv_event(&event, self.backend).await?;
                if flow.is_break() {
                    return Err(BootError::MpvTerminated);
                }
            }
        }
        Ok(BootEvent::Consumed)
    }
}
impl jfn_platform_abi::VoPump for BootPump {
    fn turn(
        &mut self,
        wait: jfn_platform_abi::VoWait,
    ) -> jfn_platform_abi::LocalBoxFuture<'_, std::ops::ControlFlow<()>> {
        Box::pin(self.drain(wait))
    }
}

/// Returns the completed boot state or the reason startup stopped.
async fn wait_for_vo_window(
    rt: &tokio::runtime::Handle,
    mpv: &MpvRuntime,
    playback: CoordinatorHandle,
    backend: &'static dyn Platform,
) -> Result<ReadyBoot, BootError> {
    let mpv = mpv.handle()?;
    let shutdown_wake = crate::manager::BootShutdownWake::start(
        rt,
        Arc::downgrade(&mpv),
        playback.shutdown().clone(),
    );
    tracing::info!(target: "Main", "Waiting for mpv window...");
    let started = std::time::Instant::now();
    let mut pump = BootPump {
        mpv,
        backend,
        boot: BackgroundCapture::Pending,
        playback,
        outcome: Err(BootError::MpvTerminated),
    };
    let waited = caught(backend.mpv_host().run_vo_wait(&mut pump)).await;
    if matches!(waited, Ok(Ok(()))) && pump.outcome.is_ok() {
        tracing::info!(target: "Main", "mpv window ready in {} ms", started.elapsed().as_millis());
    }
    // The wake task has ended on every path out of the wait, an unwinding one
    // included.
    shutdown_wake.stop().await;
    match waited {
        Ok(Ok(())) => pump.outcome,
        Ok(Err(error)) => Err(error.into()),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[derive(Debug, thiserror::Error)]
enum DeviceProfileError {
    #[error("mpv handle: {0}")]
    Mpv(#[from] jfn_mpv::Error),
    #[error("mpv capabilities: {0}")]
    Capabilities(#[from] jfn_mpv::ReadError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

fn device_profile(
    mpv: &MpvRuntime,
    settings: &CurrentSettings,
) -> Result<String, DeviceProfileError> {
    let capabilities = jfn_mpv::capabilities::query(mpv.handle()?.as_ref())?;
    let force_transcoding = settings.read(Settings::force_transcoding);
    let decoders: Vec<jfn_jellyfin::Codec> = capabilities
        .decoders
        .into_iter()
        .map(|c| jfn_jellyfin::Codec {
            name: c.name,
            kind: match c.kind {
                jfn_mpv::capabilities::MediaKind::Video => jfn_jellyfin::MediaKind::Video,
                jfn_mpv::capabilities::MediaKind::Audio => jfn_jellyfin::MediaKind::Audio,
                jfn_mpv::capabilities::MediaKind::Subtitle => jfn_jellyfin::MediaKind::Subtitle,
            },
        })
        .collect();
    let profile = jfn_jellyfin::build_device_profile(
        &decoders,
        &capabilities.demuxers,
        "Jellium Desktop",
        APP_VERSION_FULL,
        force_transcoding,
    )?;
    tracing::info!(target: "Main", "Device profile: {profile}");
    Ok(profile)
}

/// Consumes the browser bootstrap and returns its initialized session.
fn initialize_cef(
    rt: &tokio::runtime::Handle,
    runtime: BrowserCef,
    native: &InitializedNative,
    shutdown: Shutdown,
    settings: CurrentSettings,
    directories: &Directories,
    opts: &StartupOptions,
) -> Result<CefInit, jfn_cef::InitError> {
    let InitializedNative { platform, gpu, .. } = native;
    let shared_textures =
        platform.platform().shared_texture_supported() && !opts.disable_gpu_compositing;
    tracing::info!(target: "Main", "[FLOW] calling CefInitialize...");
    let started = std::time::Instant::now();
    let runtime = runtime.initialize(
        platform,
        gpu,
        rt,
        shutdown,
        settings,
        &jfn_cef::InitOptions {
            log_severity: cef_severity_for_cef_filter(),
            remote_debugging_port: opts.remote_debugging_port,
            disable_gpu_compositing: !shared_textures,
            root_cache_path: directories.cache_dir()?,
        },
    )?;
    tracing::info!(target: "Main",
        "[FLOW] CefInitialize returned ok in {} ms", started.elapsed().as_millis());
    Ok(CefInit {
        runtime,
        shared_textures,
    })
}

#[derive(Debug, thiserror::Error)]
enum PlaybackStartError {
    #[error("mpv handle: {0}")]
    Mpv(#[from] jfn_mpv::Error),
    #[error(transparent)]
    Ingestion(#[from] IngestionStartError),
    #[error(transparent)]
    MediaSession(#[from] PlatformError),
}

struct PlaybackCoordination {
    backend: &'static dyn Platform,
    coordinator: PlaybackCoordinator,
    ingestion: Option<MpvIngestion>,
}

impl PlaybackCoordination {
    const fn new(coordinator: PlaybackCoordinator, backend: &'static dyn Platform) -> Self {
        Self {
            backend,
            coordinator,
            ingestion: None,
        }
    }

    fn handle(&self) -> CoordinatorHandle {
        self.coordinator.handle()
    }

    fn connect(&mut self, rt: &tokio::runtime::Handle) -> std::io::Result<()> {
        self.coordinator.connect(rt)
    }

    fn start_producers(
        &mut self,
        instance: &Instance,
        mpv: &MpvRuntime,
        theme_color: tokio::sync::watch::Receiver<Rgb>,
    ) -> Result<(), PlaybackStartError> {
        self.backend.media_session().start(instance)?;
        self.ingestion = Some(MpvIngestion::start(
            mpv.handle()?,
            self.handle(),
            theme_color,
        )?);
        Ok(())
    }

    fn stop_producers(&mut self) -> Vec<PlatformError> {
        let media = self.backend.media_session().stop();
        let ingestion = self.ingestion.take().map_or(Ok(()), |ingestion| {
            ingestion
                .stop()
                .map_err(|e| PlatformError::new("mpv ingestion", e))
        });
        [media, ingestion]
            .into_iter()
            .filter_map(Result::err)
            .collect()
    }

    async fn shutdown(mut self) -> Vec<CleanupError> {
        let mut failures: Vec<_> = self
            .stop_producers()
            .into_iter()
            .map(CleanupError::from)
            .collect();
        failures.extend(self.coordinator.stop().await.err().map(CleanupError::from));
        failures
    }
}

/// Drop cannot wait for the coordinator: it stops the producers only.
impl Drop for PlaybackCoordination {
    fn drop(&mut self) {
        for failure in self.stop_producers() {
            self.handle().shutdown().fail(failure);
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum CleanupError {
    #[error("mpv termination unconfirmed: {0}")]
    Termination(String),
    #[error(transparent)]
    Fonts(#[from] crate::shell::FontWarmupError),
    #[error(transparent)]
    Coordinator(#[from] CoordinatorError),
    #[error(transparent)]
    Shell(#[from] crate::shell::ShellShutdownError),
    #[error(transparent)]
    Cef(#[from] jfn_cef::ShutdownError),
    #[error(transparent)]
    Platform(#[from] jfn_platform_abi::PlatformBusy),
    #[error(transparent)]
    HostRelease(#[from] jfn_platform_abi::HostReleaseError),
    #[error(transparent)]
    Detach(#[from] jfn_platform_abi::DetachError),
    #[error(transparent)]
    PlatformOperation(#[from] PlatformError),
    #[error(transparent)]
    Settings(#[from] jfn_config::SettingsError),
}
#[derive(Debug)]
struct CleanupErrors(Vec<CleanupError>);
impl std::fmt::Display for CleanupErrors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, error) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_str("; ")?;
            }
            write!(f, "{error}")?;
        }
        Ok(())
    }
}
impl std::error::Error for CleanupErrors {}

#[derive(Debug, thiserror::Error)]
enum MpvStopError {
    #[error(transparent)]
    Blocking(#[from] jfn_platform_abi::BlockingError),
    #[error(transparent)]
    Terminate(#[from] jfn_mpv::boot::BootError),
    #[error("the termination did not run to its end")]
    Unanswered,
}

enum MpvPhase {
    Live {
        mpv: Arc<jfn_mpv::Handle>,
        window_wake: Option<jfn_platform_abi::WindowSubscription>,
    },
    Terminated,
}

/// Owns mpv from its start to its termination.
struct MpvRuntime {
    phase: MpvPhase,
    raw: *mut jfn_mpv::sys::mpv_handle,
    window_changes: WindowChanges,
    shutdown: Shutdown,
    backend: &'static dyn Platform,
}
impl MpvRuntime {
    fn new(
        mpv: jfn_mpv::Handle,
        playback: &CoordinatorHandle,
        backend: &'static dyn Platform,
    ) -> Self {
        let raw = mpv.raw();
        let mpv = Arc::new(mpv);
        playback.player().attach(&mpv);
        Self {
            phase: MpvPhase::Live {
                mpv,
                window_wake: None,
            },
            raw,
            window_changes: playback.window_changes().clone(),
            shutdown: playback.shutdown().clone(),
            backend,
        }
    }
    const fn raw(&self) -> *mut jfn_mpv::sys::mpv_handle {
        self.raw
    }
    fn handle(&self) -> jfn_mpv::Result<Arc<jfn_mpv::Handle>> {
        match &self.phase {
            MpvPhase::Live { mpv, .. } => Ok(Arc::clone(mpv)),
            MpvPhase::Terminated => Err(jfn_mpv::Error::uninitialized()),
        }
    }
    fn prepare_boot_wait(&mut self) -> jfn_mpv::Result<()> {
        let MpvPhase::Live { mpv, window_wake } = &mut self.phase else {
            return Err(jfn_mpv::Error::uninitialized());
        };
        jfn_playback::ingest_driver::observe_mpv_properties(mpv, self.backend.display())?;

        // force-window=yes keeps VO creation on mpv's core thread. The user's
        // mpv.conf color is only known after mpv_initialize parsed the config, so
        // the capture is async: the reply lands in the boot pump, which writes the
        // override and gates boot readiness on it.
        mpv.request_background_color()?;

        // input-default-bindings=no drops the builtin CLOSE_WIN -> quit binding;
        // the WM close button needs it back.
        mpv.quit_on_window_close()?;

        let woken = Arc::downgrade(mpv);
        *window_wake = Some(self.window_changes.subscribe(move || {
            if let Some(mpv) = woken.upgrade() {
                mpv.wakeup();
            }
        }));
        Ok(())
    }
    async fn stop(&mut self) -> Result<(), MpvStopError> {
        let MpvPhase::Live { mpv, window_wake } =
            std::mem::replace(&mut self.phase, MpvPhase::Terminated)
        else {
            return Ok(());
        };
        drop(window_wake);
        let (ended, termination) = tokio::sync::oneshot::channel();
        let shutdown = self.shutdown.clone();
        self.backend
            .run_blocking(Box::pin(async move {
                if let Err(Err(unheard)) = ended.send(jfn_mpv::boot::terminate(mpv)) {
                    shutdown.fail(PlatformError::new("mpv termination", unheard));
                }
            }))
            .await?;
        Ok(termination.await.map_err(|_| MpvStopError::Unanswered)??)
    }
    /// The end of the cleanup that owns the runtime: `cleaned` is how that
    /// cleanup ended, under [`caught`].
    async fn leave<T>(mut self, cleaned: std::thread::Result<T>) -> T {
        match cleaned {
            Ok(value) => {
                if matches!(self.phase, MpvPhase::Live { .. }) {
                    let _ = Box::leak(Box::new(self));
                }
                value
            }
            Err(panic) => {
                if let Err(error) = self.stop().await {
                    self.shutdown
                        .fail(PlatformError::new("mpv termination", error.to_string()));
                    if let MpvStopError::Blocking(error) = error {
                        error.abandon();
                    }
                }
                std::panic::resume_unwind(panic)
            }
        }
    }
}
/// Drop cannot await the termination: a live mpv is retained until the process
/// ends.
impl Drop for MpvRuntime {
    fn drop(&mut self) {
        let dropped = std::mem::replace(&mut self.phase, MpvPhase::Terminated);
        if matches!(dropped, MpvPhase::Live { .. }) {
            let _ = Box::leak(Box::new(dropped));
            self.shutdown.fail(PlatformError::new(
                "mpv termination",
                "mpv was dropped without teardown",
            ));
        }
    }
}

/// A prepared host may precede mpv acquisition; an initialized platform always
/// owns mpv. Each phase carries exactly the native resources it can own.
struct PreparedNative {
    prepared: jfn_platform_abi::PreparedPlatform,
}
struct MpvNative {
    prepared: jfn_platform_abi::PreparedPlatform,
    mpv: MpvRuntime,
    gpu: Arc<jfn_gpu_paint::Surfaces>,
}
struct InitializedNative {
    backend: &'static dyn Platform,
    platform: jfn_platform_abi::PlatformRuntime,
    mpv: MpvRuntime,
    gpu: Arc<jfn_gpu_paint::Surfaces>,
}

trait NativePhase {
    async fn cleanup(self) -> Result<(), CleanupErrors>;
}
fn detached(error: jfn_platform_abi::DetachError, rest: Result<(), CleanupError>) -> CleanupErrors {
    let mut failures = vec![CleanupError::from(error)];
    failures.extend(rest.err());
    CleanupErrors(failures)
}
fn post_window_failure(failure: jfn_platform_abi::PostWindowError<MpvStopError>) -> CleanupError {
    match failure {
        jfn_platform_abi::PostWindowError::Termination { error, post_window } => {
            let detail = error.to_string();
            if let MpvStopError::Blocking(error) = error {
                error.abandon();
            }
            post_window.abandon();
            CleanupError::Termination(detail)
        }
        jfn_platform_abi::PostWindowError::HostRelease(error) => error.into(),
    }
}
impl NativePhase for PreparedNative {
    async fn cleanup(self) -> Result<(), CleanupErrors> {
        let failed = |failure| match failure {
            jfn_platform_abi::PostWindowError::<std::convert::Infallible>::Termination {
                error,
                ..
            } => match error {},
            jfn_platform_abi::PostWindowError::HostRelease(error) => CleanupError::from(error),
        };
        match self
            .prepared
            .cleanup(std::future::ready(Ok::<(), std::convert::Infallible>(())))
            .await
        {
            Ok(()) => Ok(()),
            Err(jfn_platform_abi::PreparedCleanupError::PostWindow(failure)) => {
                Err(CleanupErrors(vec![failed(failure)]))
            }
            Err(jfn_platform_abi::PreparedCleanupError::Detach { error, rest }) => {
                Err(detached(error, rest.map_err(failed)))
            }
        }
    }
}
impl NativePhase for MpvNative {
    async fn cleanup(self) -> Result<(), CleanupErrors> {
        let Self {
            prepared, mut mpv, ..
        } = self;
        let cleaned = caught(async {
            match prepared.cleanup(mpv.stop()).await {
                Ok(()) => Ok(()),
                Err(jfn_platform_abi::PreparedCleanupError::PostWindow(failure)) => {
                    Err(CleanupErrors(vec![post_window_failure(failure)]))
                }
                Err(jfn_platform_abi::PreparedCleanupError::Detach { error, rest }) => {
                    Err(detached(error, rest.map_err(post_window_failure)))
                }
            }
        })
        .await;
        mpv.leave(cleaned).await
    }
}
impl NativePhase for InitializedNative {
    async fn cleanup(self) -> Result<(), CleanupErrors> {
        let Self {
            platform, mut mpv, ..
        } = self;
        let cleaned = caught(async {
            let mut errors: Vec<CleanupError> = platform
                .platform()
                .set_idle_inhibit(IdleInhibitLevel::None)
                .err()
                .map(CleanupError::from)
                .into_iter()
                .collect();
            match platform.cleanup(mpv.stop()).await {
                Ok(()) => {}
                Err(jfn_platform_abi::PlatformCleanupError::Busy {
                    runtime, reason, ..
                }) => {
                    // The termination only borrows mpv, which
                    // [`MpvRuntime::leave`] retains beside the runtime.
                    let _ = Box::leak(Box::new(runtime));
                    errors.push(reason.into());
                }
                Err(jfn_platform_abi::PlatformCleanupError::Termination { error, post_window }) => {
                    errors.push(post_window_failure(
                        jfn_platform_abi::PostWindowError::Termination { error, post_window },
                    ));
                }
                Err(jfn_platform_abi::PlatformCleanupError::HostRelease(error)) => {
                    errors.push(error.into());
                }
                Err(jfn_platform_abi::PlatformCleanupError::Detach { error, rest }) => {
                    errors.extend(detached(error, rest.map_err(post_window_failure)).0);
                }
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(CleanupErrors(errors))
            }
        })
        .await;
        mpv.leave(cleaned).await
    }
}
struct NativeOwner<P: NativePhase> {
    phase: Option<P>,
    shutdown: Shutdown,
}
// The only optional phase is the consumed teardown slot. Callers cannot form
// an initialized startup phase without its concrete platform and mpv owners.
#[allow(clippy::expect_used)]
impl<P: NativePhase> NativeOwner<P> {
    const fn get(&self) -> &P {
        self.phase
            .as_ref()
            .expect("native phase already consumed by teardown")
    }
    const fn get_mut(&mut self) -> &mut P {
        self.phase
            .as_mut()
            .expect("native phase already consumed by teardown")
    }
    const fn take(&mut self) -> P {
        self.phase
            .take()
            .expect("native phase already consumed by teardown")
    }

    async fn cleanup(&mut self) -> Result<(), CleanupErrors> {
        match self.phase.take() {
            Some(phase) => phase.cleanup().await,
            None => Ok(()),
        }
    }
}
impl<P: NativePhase> Drop for NativeOwner<P> {
    fn drop(&mut self) {
        if self.phase.is_some() {
            self.shutdown.fail(PlatformError::new(
                "native cleanup",
                "the platform was dropped without teardown",
            ));
        }
    }
}

/// Cleanup order is intentional: producers and CEF drain before native
/// backend cleanup, mpv termination, and post-window cleanup.
struct StartupResources<P: NativePhase> {
    services: Services,
    native: NativeOwner<P>,
}
impl StartupResources<PreparedNative> {
    fn with_mpv(
        &mut self,
        mpv: MpvRuntime,
        gpu: Arc<jfn_gpu_paint::Surfaces>,
    ) -> StartupResources<MpvNative> {
        let PreparedNative { prepared } = self.native.take();
        StartupResources {
            services: self.services.advance(),
            native: NativeOwner {
                phase: Some(MpvNative { prepared, mpv, gpu }),
                shutdown: self.native.shutdown.clone(),
            },
        }
    }
}
impl StartupResources<MpvNative> {
    /// A failure leaves this phase in place for the scope that owns it.
    async fn initialize(
        &mut self,
        live: &LivePlatform,
        rt: &tokio::runtime::Handle,
    ) -> Result<StartupResources<InitializedNative>, jfn_platform_abi::PlatformInitError> {
        let MpvNative { prepared, mpv, gpu } = self.native.take();
        let backend = prepared.platform();
        let failing = self.native.shutdown.clone();
        let initialized = prepared.initialize(
            live,
            rt,
            Arc::clone(&gpu),
            mpv.raw().cast(),
            Box::new(move |error| failing.fail(error)),
        );
        match initialized.await {
            Ok(platform) => Ok(StartupResources {
                services: self.services.advance(),
                native: NativeOwner {
                    phase: Some(InitializedNative {
                        backend,
                        platform,
                        mpv,
                        gpu,
                    }),
                    shutdown: self.native.shutdown.clone(),
                },
            }),
            Err((error, prepared)) => {
                self.native.phase = Some(MpvNative { prepared, mpv, gpu });
                Err(error)
            }
        }
    }
}
struct Services {
    shutdown: Shutdown,
    cleaned: bool,
    backend: Option<&'static dyn Platform>,
    fonts: Option<crate::shell::FontWarmup>,
    cef: Option<CefInit>,
    shell: Option<crate::shell::Shell>,
    settings: Option<SettingsWriter>,
    playback: Option<PlaybackCoordination>,
}
impl Services {
    /// Services with nothing left to clean up.
    const fn spent(shutdown: Shutdown) -> Self {
        Self {
            shutdown,
            cleaned: true,
            backend: None,
            fonts: None,
            cef: None,
            shell: None,
            settings: None,
            playback: None,
        }
    }

    /// Hands the services to the next phase's owner; these become spent.
    fn advance(&mut self) -> Self {
        let spent = Self::spent(self.shutdown.clone());
        std::mem::replace(self, spent)
    }

    async fn cleanup(&mut self) -> Result<(), CleanupErrors> {
        if std::mem::replace(&mut self.cleaned, true) {
            return Ok(());
        }
        let drained = caught(self.drain()).await;
        let playback = match self.playback.take() {
            Some(playback) => playback.shutdown().await,
            None => Vec::new(),
        };
        let mut failures = match drained {
            Ok(failures) => failures,
            Err(panic) => std::panic::resume_unwind(panic),
        };
        failures.extend(playback);
        if failures.is_empty() {
            Ok(())
        } else {
            Err(CleanupErrors(failures))
        }
    }

    /// Everything [`Self::cleanup`] does ahead of the coordinator's shutdown.
    async fn drain(&mut self) -> Vec<CleanupError> {
        let mut failures = Vec::new();
        if let Some(fonts) = self.fonts.take()
            && let Err(error) = fonts.join()
        {
            failures.push(error.into());
        }
        if let Some(backend) = self.backend {
            backend.mpv_host().detach();
            if let Some(host) = backend.cef_host() {
                host.stop_frame_driver();
            }
        }
        if let Some(playback) = &mut self.playback {
            failures.extend(
                playback
                    .stop_producers()
                    .into_iter()
                    .map(CleanupError::from),
            );
        }
        if let Some(settings) = self.settings.take()
            && let Err(error) = settings.stop()
        {
            failures.push(error.into());
        }
        if let Some(shell) = self.shell.take()
            && let Err(error) = shell.shutdown().await
        {
            failures.push(error.into());
        }
        if let Some(mut cef) = self.cef.take()
            && let Err(error) = cef.runtime.try_shutdown().await
        {
            failures.push(error.into());
            cef.runtime.abandon();
        }
        failures
    }
}
impl Drop for Services {
    fn drop(&mut self) {
        if !self.cleaned {
            self.shutdown.fail(PlatformError::new(
                "startup/runtime cleanup",
                "the services were dropped without teardown",
            ));
        }
    }
}
impl<P: NativePhase> StartupResources<P> {
    async fn cleanup(&mut self) -> Result<(), CleanupErrors> {
        let services = caught(self.services.cleanup()).await;
        let native = self.native.cleanup().await;
        let services = match services {
            Ok(services) => services,
            Err(panic) => std::panic::resume_unwind(panic),
        };
        let mut failures = services.err().map_or_else(Vec::new, |e| e.0);
        if let Err(errors) = native {
            failures.extend(errors.0);
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(CleanupErrors(failures))
        }
    }

    /// The end of the scope that owns these resources: `outcome` is how the
    /// scope's body ended, under [`caught`].
    async fn leave<T>(&mut self, outcome: std::thread::Result<T>) -> Result<T, CleanupErrors> {
        let cleaned = self.cleanup().await.inspect_err(|error| {
            tracing::error!(target: "Main", "startup/runtime cleanup: {error}");
        });
        match outcome {
            Ok(value) => cleaned.map(|()| value),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }
}

type ManagerTask = tokio::task::JoinHandle<Result<(), crate::manager::ManagerError>>;

struct StartedOverlay {
    manager_task: ManagerTask,
    overlay: jfn_cef::WebOverlay,
    frame_driver: Result<(), PlatformError>,
}

struct RunningRuntime<'a> {
    resources: &'a mut StartupResources<InitializedNative>,
    manager_task: ManagerTask,
    playback: CoordinatorHandle,
    settings: CurrentSettings,
    _overlay: jfn_cef::WebOverlay,
}
impl RunningRuntime<'_> {
    async fn run(
        mut self,
        frame_driver: Result<(), PlatformError>,
        ingestion: Result<(), PlaybackStartError>,
    ) -> c_int {
        let backend = self.resources.native.get().backend;
        if let Err(error) = &frame_driver {
            tracing::error!(target: "Main", "{error}");
            self.playback.shutdown().request();
        }
        if let Err(error) = &ingestion {
            tracing::error!(target: "Main", "{error}");
            // The manager already exists, so startup failure can drain browsers
            // through the normal main-loop path instead of abandoning them.
            self.playback.shutdown().request();
        }
        backend.run_main_loop().await;
        let saved_geometry = self
            .settings
            .read(|settings| settings.window_geometry().clone());
        let geometry = WindowGeometryController::new(backend)
            .at_exit(saved_geometry, self.playback.snapshot().screen);
        if let Err(error) = &geometry {
            tracing::error!(target: "Main", "window geometry not persisted: {error}");
        }
        let geometry_failed = geometry.is_err();
        let saved = match geometry {
            Ok(Some(geometry)) => self
                .settings
                .change(|settings| settings.set_window_geometry(geometry)),
            Ok(None) | Err(_) => self.settings.save(),
        };
        if let Err(error) = &saved {
            tracing::error!(target: "Main", "{error}");
        }
        let manager = (&mut self.manager_task)
            .await
            .map_err(RuntimeShutdownError::from)
            .and_then(|r| r.map_err(RuntimeShutdownError::from));
        if let Err(error) = &manager {
            tracing::error!(target: "Main", "shutdown manager: {error}");
        }
        // InitializedCef independently requires confirmed drain; manager failure
        // never becomes permission to shut down still-live browsers.
        let cleanup = self.resources.cleanup().await;
        if let Err(error) = &cleanup {
            tracing::error!(target: "Main", "shutdown: {error}");
        }
        if frame_driver.is_err()
            || ingestion.is_err()
            || geometry_failed
            || saved.is_err()
            || manager.is_err()
            || cleanup.is_err()
        {
            EXIT_FAILURE
        } else {
            EXIT_SUCCESS
        }
    }
}

fn boot_display_hz(
    mpv: &jfn_mpv::Handle,
    playback: &CoordinatorHandle,
    display: &jfn_gpu_paint::DisplayRefresh,
) -> jfn_mpv::Result<(f64, Option<jfn_gpu_paint::RefreshRate>)> {
    playback.seed_display_hz(mpv)?;
    let hz = playback.display_hz();
    let rate = jfn_gpu_paint::RefreshRate::from_hz(hz);
    if let Some(rate) = rate {
        display.report(jfn_gpu_paint::RefreshSource::MpvDisplayFps, rate);
    }
    Ok((hz, rate))
}

#[derive(Debug, thiserror::Error)]
enum MpvReconcileError {
    #[error("window state: {0}")]
    WindowState(#[from] WindowStateError),
    #[error(transparent)]
    Size(#[from] jfn_platform_abi::Unrepresentable),
    #[error("clamp: {0}")]
    Clamp(#[from] jfn_platform_abi::geometry::ClampError),
    #[error("mpv: {0}")]
    Mpv(#[from] jfn_mpv::Error),
}

fn boot_mpv_reconcile(
    backend: &'static dyn Platform,
    mpv: &jfn_mpv::Handle,
    hz: f64,
    settings: &CurrentSettings,
) -> Result<(), MpvReconcileError> {
    let saved = settings.read(|settings| settings.window_geometry().clone());
    let window = backend.window_owner().source().window_state()?;
    let scale = backend.scale()?;
    tracing::info!(target: "Main",
        "[FLOW] scale={scale} fullscreen={} display-hz={hz}",
        window.fullscreen
    );

    // Saved intent, not an observation: the OS may still be applying the
    // maximize, and a set_geometry landing mid-flight leaves mpv's stored
    // window size disagreeing with the visible window.
    let locked = saved.maximized || window.fullscreen || window.maximized;
    let (Some(logical), Some(physical)) = (saved.logical, saved.physical) else {
        return Ok(());
    };
    let reconciled = backend
        .window_owner()
        .reconcile_mpv_size(scale, logical, physical, locked)?;
    if let Some(resized) = reconciled {
        let clamped = backend.clamp_window_geometry(&WindowGeometry {
            w: resized.w,
            h: resized.h,
            placement: saved.placement,
        })?;
        let geom_str = format!("{}x{}", clamped.w, clamped.h);
        tracing::info!(target: "Main",
            "[FLOW] scale {scale}, saved {}x{} logical at {}x{} physical, resize to {}",
            logical.w, logical.h,
            physical.w, physical.h, geom_str);
        mpv.set_geometry(&geom_str)?;
    }
    Ok(())
}

async fn start_web_overlay(
    rt: &tokio::runtime::Handle,
    cef: &CefInit,
    platform: &jfn_platform_abi::PlatformRuntime,
    shell: &ShellHandle,
    lifecycle: UnboundedReceiver<LifecycleEvent>,
    config: jfn_cef::WebOverlayConfig,
) -> Result<StartedOverlay, StartupError> {
    let manager = crate::manager::jfn_manager_prepare(
        rt,
        platform.live().clone(),
        lifecycle,
        config.playback.shutdown().clone(),
    );
    let started = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        jfn_cef::WebOverlay::start(&cef.runtime, config)
            .inspect(|overlay| shell.web_started(overlay.clone()))
    }));
    // A manager that is not activated has its task awaited to its end before
    // this returns or unwinds.
    let overlay = match started {
        Ok(Ok(overlay)) => overlay,
        Ok(Err(error)) => {
            if let Err(unreleased) = manager.release().await {
                platform
                    .lease()
                    .failed(PlatformError::new("unactivated manager", unreleased));
            }
            return Err(error.into());
        }
        Err(panic) => {
            if let Err(unreleased) = manager.release().await {
                platform
                    .lease()
                    .failed(PlatformError::new("unactivated manager", unreleased));
            }
            std::panic::resume_unwind(panic)
        }
    };
    let manager_task = match manager.activate(overlay.clone()) {
        Ok(manager_task) => manager_task,
        // The browsers are running, and only the manager would have closed them.
        Err(unmanaged) => {
            if let Err(error) = overlay.close().await {
                platform
                    .lease()
                    .failed(PlatformError::new("unmanaged web overlay", error));
            }
            return Err(unmanaged.into());
        }
    };

    let frame_driver = platform.platform().cef_host().map_or(Ok(()), |host| {
        host.start_frame_driver(std::sync::Arc::new({
            let overlay = overlay.clone();
            move || overlay.send_external_begin_frame()
        }))
    });

    Ok(StartedOverlay {
        manager_task,
        overlay,
        frame_driver,
    })
}

fn application_metadata(
    directories: &Directories,
    cef_version: &CefVersion,
    log_file: Option<&Path>,
) -> std::io::Result<ApplicationMetadata> {
    Ok(ApplicationMetadata {
        app_version: APP_VERSION_FULL.to_owned(),
        cef_version: cef_version.to_string(),
        config_dir: std::path::absolute(directories.config_dir()?)?,
        log_file: log_file.map(std::path::absolute).transpose()?,
    })
}

struct Startup {
    opts: StartupOptions,
    directories: Directories,
    settings: Settings,
    cef: BrowserCef,
    metadata: ApplicationMetadata,
    live: LivePlatform,
    shutdown: Shutdown,
    display_refresh: jfn_gpu_paint::DisplayRefresh,
    lifecycle: UnboundedReceiver<LifecycleEvent>,
    router: Arc<jfn_input::Router>,
    shell: shell::actor::Channel,
}

enum CefStart {
    Started,
    AfterWindow(BrowserCef),
}

struct Launch {
    #[cfg(not(target_os = "linux"))]
    backend: PreparedBackend,
    cef: BrowserCef,
    #[cfg(target_os = "linux")]
    cli: cli::Cli,
    directories: Directories,
    settings: Settings,
    log: RunningLog,
    opts: StartupOptions,
    version: CefVersion,
}

impl Launch {
    fn start(
        shutdown: &Shutdown,
        #[cfg(not(target_os = "linux"))] playback: &PlaybackCoordinator,
        #[cfg(not(target_os = "linux"))] router: &Arc<jfn_input::Router>,
        #[cfg(target_os = "macos")] shell: &shell::actor::Channel,
    ) -> Result<ControlFlow<c_int, Self>, LaunchError> {
        #[cfg(not(target_os = "linux"))]
        let backend = crate::platform_install::prepare_early(
            playback.handle(),
            Arc::clone(router),
            #[cfg(target_os = "macos")]
            shell.handle(),
        )?;

        let cef = match LoadedCef::load()?.dispatch()? {
            ProcessDispatch::Browser(runtime) => runtime,
            ProcessDispatch::SubprocessExit(code) => return Ok(ControlFlow::Break(code)),
        };

        let version = cef.version().clone();

        let cli = cli::Cli::parse();
        if cli.version {
            println!("jellium-desktop {APP_VERSION_FULL}\n\nCEF {version}\n");
            std::io::Write::flush(&mut std::io::stdout()).map_err(LaunchError::VersionOutput)?;
            jfn_mpv::probe::jfn_mpv_print_version_info()?;
            return Ok(ControlFlow::Break(EXIT_SUCCESS));
        }
        let directories = Directories::new(
            cli.config_dir.as_ref().map(Into::into),
            cli.cache_dir.as_ref().map(Into::into),
        );
        let settings = Settings::load(&directories)?;

        let opts = StartupOptions::resolve(&cli, &settings, &directories)?;
        let log = init_logging(
            opts.log_file.as_deref(),
            &opts.log_level,
            &version,
            shutdown.clone(),
        )?;
        Ok(ControlFlow::Continue(Self {
            #[cfg(not(target_os = "linux"))]
            backend,
            cef,
            #[cfg(target_os = "linux")]
            cli,
            directories,
            settings,
            log,
            opts,
            version,
        }))
    }
}

/// The failures that end the app. Each is logged as it arrives; one the log
/// cannot carry is printed on the console.
struct FailureLog {
    arriving: UnboundedReceiver<Failure>,
    /// Held once logging has started.
    console: Option<Console>,
    unprinted: Vec<PlatformError>,
    failed: bool,
}

impl FailureLog {
    const fn new(arriving: UnboundedReceiver<Failure>) -> Self {
        Self {
            arriving,
            console: None,
            unprinted: Vec::new(),
            failed: false,
        }
    }

    /// Reports each failure as it arrives, until the app's run has ended and
    /// every failure sent by then is reported.
    async fn follow(mut self, mut run_ended: oneshot::Receiver<()>) -> Self {
        loop {
            let failure = tokio::select! {
                biased;
                Some(failure) = self.arriving.recv() => failure,
                _ = &mut run_ended => return self,
            };
            self.failed = true;
            match (failure, self.console.take()) {
                (Failure::Platform(error), console) => {
                    self.console = console;
                    tracing::error!(target: "Main", "{error}");
                }
                (Failure::Log(error), None) => self.unprinted.push(error),
                // The console blocks, so it is written off the shared workers.
                (Failure::Log(error), Some(mut console)) => {
                    let printing = tokio::task::spawn_blocking(move || {
                        let printed = writeln!(console, "{error}");
                        (console, error, printed)
                    });
                    match printing.await {
                        Ok((console, error, printed)) => {
                            self.console = Some(console);
                            if let Err(source) = printed {
                                self.unprinted.push(error);
                                self.unprinted
                                    .push(PlatformError::new("log console", source));
                            }
                        }
                        Err(error) => self
                            .unprinted
                            .push(PlatformError::new("log console", error)),
                    }
                }
            }
        }
    }

    /// Logs what arrived after [`Self::follow`] ended, while the log is open.
    fn log_arrived(&mut self) {
        while let Ok(failure) = self.arriving.try_recv() {
            self.failed = true;
            match failure {
                Failure::Platform(error) if tracing::dispatcher::has_been_set() => {
                    tracing::error!(target: "Main", "{error}");
                }
                Failure::Platform(error) | Failure::Log(error) => self.unprinted.push(error),
            }
        }
    }

    /// Prints every failure the log did not carry, and says whether any failure
    /// arrived at all.
    fn close(&mut self) -> bool {
        self.arriving.close();
        while let Ok(Failure::Log(error) | Failure::Platform(error)) = self.arriving.try_recv() {
            self.failed = true;
            self.unprinted.push(error);
        }
        for error in self.unprinted.drain(..) {
            let printed = self
                .console
                .as_mut()
                .is_some_and(|console| writeln!(console, "{error}").is_ok());
            if !printed {
                eprintln!("{error}");
            }
        }
        self.failed
    }
}

impl Drop for FailureLog {
    /// A panic on the way out still leaves every failure printed.
    fn drop(&mut self) {
        self.close();
    }
}

/// Runs the app to its end. Any failure reported to [`Shutdown`] makes the exit
/// code a failure.
#[must_use]
pub fn jfn_app_main() -> c_int {
    // Outlives everything the app builds, so a panic's unwinding is logged too.
    let mut log = None;
    let (shutdown, arriving) = Shutdown::new();
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        launch(shutdown, FailureLog::new(arriving), &mut log)
    }));
    let ended = ended.map(|launched| match launched {
        Ok((code, mut failures)) => {
            failures.log_arrived();
            (code, Some(failures))
        }
        Err(error) => {
            tracing::error!(target: "Main", "failure log: {error}");
            (EXIT_FAILURE, None)
        }
    });
    let log_closed = log.map_or(Ok(()), RunningLog::end);
    if let Err(error) = &log_closed {
        eprintln!("{error}");
    }
    match ended {
        Ok((code, failures)) => {
            let failed = failures.is_some_and(|mut failures| failures.close());
            if failed || log_closed.is_err() {
                EXIT_FAILURE
            } else {
                code
            }
        }
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Builds what the whole app shares, runs the process on its runtime and drops
/// both. Hands back the failures, so those of the drops are reported too.
fn launch(
    shutdown: Shutdown,
    mut failures: FailureLog,
    log: &mut Option<RunningLog>,
) -> Result<(c_int, FailureLog), tokio::task::JoinError> {
    let live = LivePlatform::preparing();
    let (lifecycle, reported_lifecycle) = tokio::sync::mpsc::unbounded_channel();
    let playback = PlaybackCoordinator::new(
        live.clone(),
        Lifecycle::new(lifecycle, shutdown.clone()),
        shutdown.clone(),
        WindowChanges::new(),
    );
    let router = Arc::new(jfn_input::Router::new(live.clone(), playback.handle()));
    let shell = shell::actor::Channel::new(shutdown.clone());

    let launch = match Launch::start(
        &shutdown,
        #[cfg(not(target_os = "linux"))]
        &playback,
        #[cfg(not(target_os = "linux"))]
        &router,
        #[cfg(target_os = "macos")]
        &shell,
    ) {
        Ok(ControlFlow::Continue(launch)) => launch,
        Ok(ControlFlow::Break(code)) => return Ok((code, failures)),
        Err(error) => {
            eprintln!("{error}");
            return Ok((EXIT_FAILURE, failures));
        }
    };
    failures.console = Some(log.insert(launch.log).console());
    #[cfg(target_os = "linux")]
    match jfn_linux_util::mesa::apply_compression_workarounds(launch.version.major) {
        Ok(applied) => {
            for (var, value) in applied {
                tracing::info!(target: "Main", "CEF {} on Linux: {var}={value}", launch.version.major);
            }
        }
        Err(error) => {
            tracing::error!(target: "Main", "Mesa debug variable: {error}");
            return Ok((EXIT_FAILURE, failures));
        }
    }
    let metadata = match application_metadata(
        &launch.directories,
        &launch.version,
        launch.opts.log_file.as_deref(),
    ) {
        Ok(metadata) => metadata,
        Err(error) => {
            tracing::error!(target: "Main", "application metadata: {error}");
            return Ok((EXIT_FAILURE, failures));
        }
    };

    // The process's one shared runtime: its handle reaches every component
    // through signatures. The main thread is never one of its workers; it
    // runs the process on the runtime from here, for the rest of its life.
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(e) => {
            tracing::error!(target: "Main", "tokio runtime: {e}");
            return Ok((EXIT_FAILURE, failures));
        }
    };
    let display_refresh = jfn_gpu_paint::DisplayRefresh::default();
    let (run_ended, followed) = oneshot::channel();
    let following = runtime.spawn(failures.follow(followed));
    runtime.block_on(async {
        let code = async {
            #[cfg(target_os = "linux")]
            let backend = match crate::platform_install::prepare_from_cli(
                &launch.cli,
                runtime.handle(),
                &launch.directories,
                playback.handle(),
                Arc::clone(&router),
                display_refresh.clone(),
            )
            .await
            {
                Ok(backend) => backend,
                Err(error) => {
                    tracing::error!(target: "Main", "platform startup: {error}");
                    return EXIT_FAILURE;
                }
            };
            #[cfg(not(target_os = "linux"))]
            let backend = launch.backend;
            let startup = Startup {
                opts: launch.opts,
                directories: launch.directories,
                settings: launch.settings,
                cef: launch.cef,
                metadata,
                live,
                shutdown,
                display_refresh,
                lifecycle: reported_lifecycle,
                router,
                shell,
            };
            run_process(runtime.handle(), startup, playback, backend).await
        }
        .await;
        drop(run_ended);
        Ok((code, following.await?))
    })
}

async fn run_process(
    rt: &tokio::runtime::Handle,
    startup: Startup,
    playback: PlaybackCoordinator,
    backend: PreparedBackend,
) -> c_int {
    if let Err(e) = backend.prepared.platform().install_shutdown_handler(
        rt,
        Box::new({
            let shutdown = startup.shutdown.clone();
            move || shutdown.request()
        }),
    ) {
        tracing::error!(target: "Main", "installing the shutdown handler: {e}");
        return EXIT_FAILURE;
    }

    let instance = match startup
        .directories
        .config_dir()
        .and_then(|config_dir| Instance::for_config_dir(&config_dir))
    {
        Ok(instance) => instance,
        Err(e) => {
            tracing::error!(target: "Main", "establishing instance identity: {e}");
            return EXIT_FAILURE;
        }
    };
    // The accept loop lives on the runtime's workers while `run_app` keeps the
    // main thread in the native loop.
    let listening = Listener::try_start(
        &startup.directories,
        &instance,
        crate::instance_ipc::jfn::handle,
        startup.shutdown.clone(),
    )
    .await;
    match listening {
        Start::Started(listener) => {
            let code = Box::pin(run_app(rt, &instance, startup, playback, backend)).await;
            match listener.shutdown().await {
                Ok(()) => code,
                Err(e) => {
                    tracing::error!(target: "Main", "instance IPC: {e}");
                    EXIT_FAILURE
                }
            }
        }
        Start::AlreadyRunning => notify_running(&startup.directories, &instance).await,
        Start::Failed(e) => {
            tracing::error!(target: "Main", "could not start instance IPC: {e}");
            EXIT_FAILURE
        }
    }
}

/// Runs `future` to its end. A panic out of one of its polls comes back as
/// the `Err` that `catch_unwind` gives, so the caller can still await what
/// has to happen on the way out before the panic goes on.
async fn caught<F: Future>(future: F) -> std::thread::Result<F::Output> {
    use std::task::Poll;
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|cx| {
        let polled =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| future.as_mut().poll(cx)));
        match polled {
            Ok(Poll::Ready(value)) => Poll::Ready(Ok(value)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(panic) => Poll::Ready(Err(panic)),
        }
    })
    .await
}

async fn notify_running(directories: &Directories, instance: &Instance) -> c_int {
    let acked = async {
        let mut stream = Stream::connect(directories, instance).await?;
        stream.send(&Request::Ping).await?;
        stream.recv::<Response>().await
    }
    .await;
    match acked {
        Ok(Some(_)) => {
            tracing::info!(target: "Main", "Signaled existing instance, exiting");
            EXIT_SUCCESS
        }
        Ok(None) => {
            tracing::error!(target: "Main", "existing instance closed without ack");
            EXIT_FAILURE
        }
        Err(e) => {
            tracing::error!(target: "Main", "could not signal existing instance: {e}");
            EXIT_FAILURE
        }
    }
}

/// Each startup phase below is the body of a scope that owns the resources of
/// that phase: the body runs under [`caught`] and the owner leaves the scope
/// through [`StartupResources::leave`], which awaits the teardown on every
/// path out of the body.
async fn run_app(
    rt: &tokio::runtime::Handle,
    instance: &Instance,
    startup: Startup,
    playback: PlaybackCoordinator,
    backend: PreparedBackend,
) -> c_int {
    let PreparedBackend {
        prepared,
        #[cfg(target_os = "linux")]
        display,
    } = backend;
    let backend = prepared.platform();
    let mut resources = StartupResources {
        services: Services {
            shutdown: startup.shutdown.clone(),
            fonts: None,
            cleaned: false,
            backend: Some(backend),
            cef: None,
            shell: None,
            settings: None,
            playback: Some(PlaybackCoordination::new(playback, backend)),
        },
        native: NativeOwner {
            phase: Some(PreparedNative { prepared }),
            shutdown: startup.shutdown.clone(),
        },
    };
    let starting = start_prepared(
        rt,
        instance,
        startup,
        #[cfg(target_os = "linux")]
        display,
        &mut resources,
    );
    let outcome = Box::pin(caught(async {
        starting.await.unwrap_or_else(|error| error.report())
    }))
    .await;
    resources.leave(outcome).await.unwrap_or(EXIT_FAILURE)
}

/// Startup while only the prepared platform is held: up to the mpv handle.
async fn start_prepared(
    rt: &tokio::runtime::Handle,
    instance: &Instance,
    startup: Startup,
    #[cfg(target_os = "linux")] display: jfn_gpu_paint::DisplayServer,
    resources: &mut StartupResources<PreparedNative>,
) -> Result<c_int, StartupError> {
    let opts = &startup.opts;
    let warmup = shell::FontWarmup::start()?;
    let fonts = warmup.fonts();
    resources.services.fonts = Some(warmup);
    let backend = resources.native.get().prepared.platform();
    // Boot geometry resolves before the host prepare so its display probes
    // hit the real server, not the mpv proxy the prepare may install.
    let boot =
        WindowGeometryController::new(backend).boot(startup.settings.window_geometry().clone())?;
    let mpv_boot = backend.window_owner().apply_boot_geometry(&boot);

    // The process's one GPU device, held from here for the life of the app.
    // It opens before the host prepare so that the GPU instance it creates
    // exists before anything the prepare installs — see `Surfaces::open`.
    let gpu_failed = {
        let shutdown = startup.shutdown.clone();
        move |error| shutdown.fail(PlatformError::new("GPU device", error))
    };
    let gpu = Arc::new(
        jfn_gpu_paint::Surfaces::open(
            #[cfg(target_os = "linux")]
            display,
            startup.display_refresh.clone(),
            gpu_failed,
        )
        .await?,
    );

    let decorations = startup.settings.configured_window_decorations();
    setup_mpv_environment(backend, &gpu, &startup.directories, decorations)
        .await
        .map_err(StartupError::MpvEnvironment)?;

    // Hosts that own their toplevel create it here, before mpv init, so its
    // window ID can be handed to mpv as `wid`.
    backend
        .mpv_host()
        .ensure_host_window()
        .await
        .map_err(StartupError::HostWindow)?;

    let mpv_log_level = mpv_log_level_from_filter();

    // mpv's --geometry takes physical pixels (see m_geometry_apply in
    // third_party/mpv/options/m_option.c). Window boot options only apply
    // when mpv owns the window; toplevel-owning backends size and
    // position/maximize the host window themselves.
    let mpv_started = std::time::Instant::now();
    let audio_spdif = opts.audio_passthrough.audio_spdif();
    let mpv = jfn_mpv::boot::MpvBoot {
        display_backend: match backend.display() {
            DisplayBackend::Wayland => jfn_mpv::boot::DisplayBackend::Wayland {
                client_side_decorations: backend.resolve_window_decorations(decorations)
                    == WindowDecorations::Csd,
            },
            DisplayBackend::X11 => jfn_mpv::boot::DisplayBackend::X11,
            DisplayBackend::Windows | DisplayBackend::MacOS => jfn_mpv::boot::DisplayBackend::Other,
        },
        hwdec: opts.hwdec.as_str(),
        user_agent: &format!("JelliumDesktop/{APP_VERSION_FULL}"),
        audio_passthrough: audio_spdif.as_deref(),
        audio_exclusive: opts.audio_exclusive,
        audio_channels: Some(opts.audio_channels.as_str()).filter(|channels| !channels.is_empty()),
        geometry: mpv_boot.as_ref().map(|w| w.geometry.as_str()),
        wid: backend.mpv_host().embed_wid(),
        force_window_position: mpv_boot.as_ref().is_some_and(|w| w.force_position),
        screen: match mpv_boot.as_ref().and_then(|w| w.screen.as_ref()) {
            Some(MpvScreen::Index(index)) => jfn_mpv::boot::BootScreen::Index(*index),
            Some(MpvScreen::Name(name)) => {
                jfn_mpv::boot::BootScreen::Name(name.as_str().to_owned())
            }
            None => jfn_mpv::boot::BootScreen::Default,
        },
        window_maximized_at_boot: mpv_boot.as_ref().is_some_and(|w| w.maximized),
        mpv_log_level,
    }
    .start()?;
    let playback = resources
        .services
        .playback
        .as_ref()
        .map(PlaybackCoordination::handle)
        .ok_or(StartupError::PlaybackMissing)?;
    let mpv = MpvRuntime::new(mpv, &playback, backend);
    let mut resources = resources.with_mpv(mpv, Arc::clone(&gpu));
    tracing::info!(target: "Main",
        "[FLOW] mpv handle initialized in {} ms", mpv_started.elapsed().as_millis());
    let outcome = Box::pin(caught(start_mpv(
        rt,
        instance,
        startup,
        fonts,
        &mut resources,
    )))
    .await;
    Ok(resources.leave(outcome).await.unwrap_or(EXIT_FAILURE))
}

/// Startup while mpv is held and the platform is not yet initialized.
async fn start_mpv(
    rt: &tokio::runtime::Handle,
    instance: &Instance,
    startup: Startup,
    fonts: shell::Fonts,
    resources: &mut StartupResources<MpvNative>,
) -> c_int {
    if let Err(error) = resources.native.get_mut().mpv.prepare_boot_wait() {
        tracing::error!(target: "Main", "mpv startup requests: {error}");
        return EXIT_FAILURE;
    }

    // Platform init precedes both the shell overlay and `CefInitialize`: the
    // overlay's surface needs the backend's compositor devices, and the
    // connect screen must be on screen while CEF is still starting.
    let initialized = resources.initialize(&startup.live, rt).await;
    let mut resources = match initialized {
        Ok(resources) => resources,
        Err(error) => {
            tracing::error!(target: "Main", "{error}");
            return EXIT_FAILURE;
        }
    };
    let outcome = caught(async {
        start_initialized(rt, instance, startup, fonts, &mut resources)
            .await
            .unwrap_or_else(|error| error.report())
    })
    .await;
    resources.leave(outcome).await.unwrap_or(EXIT_FAILURE)
}

/// Startup from the initialized platform on, and the run that follows it.
async fn start_initialized(
    rt: &tokio::runtime::Handle,
    instance: &Instance,
    startup: Startup,
    fonts: shell::Fonts,
    resources: &mut StartupResources<InitializedNative>,
) -> Result<c_int, StartupError> {
    let Startup {
        opts,
        directories,
        settings,
        cef,
        metadata,
        live,
        shutdown,
        display_refresh: _,
        lifecycle,
        router,
        shell: channel,
    } = startup;
    let writer = SettingsWriter::start(settings, {
        let shutdown = shutdown.clone();
        move |error| shutdown.fail(PlatformError::new("settings", error))
    })?;
    let settings = writer.current();
    resources.services.settings = Some(writer);
    let playback = resources
        .services
        .playback
        .as_ref()
        .map(PlaybackCoordination::handle)
        .ok_or(StartupError::PlaybackMissing)?;
    let backend = resources.native.get().backend;
    let platform = &resources.native.get().platform;
    let gpu = &resources.native.get().gpu;
    tracing::info!(target: "Main", "Platform init ok");
    let theme_color = ThemeColor::new();
    let shell_handle = channel.handle();
    let menu = AppMenu::new(live, shell_handle.clone(), shutdown.clone());
    let (shell, readiness) = shell::shell_start(
        platform,
        Arc::clone(gpu),
        channel,
        shell::Application {
            metadata,
            actions: menu.shell_actions(),
            theme_color: theme_color.subscribe(),
            connect_screen: theme_color.connect_screen(),
            chrome: playback.chrome().subscribe(),
            router: Arc::clone(&router),
            window_changes: playback.window_changes().clone(),
            settings: settings.clone(),
            directories: directories.clone(),
            fonts,
        },
    )?;
    resources.services.shell = Some(shell);
    // fontdb's directory walk must not run while Chromium is manipulating
    // process file descriptors.
    if let Some(fonts) = resources.services.fonts.take() {
        fonts.join()?;
    }

    // CEF's process bring-up needs nothing mpv owns; where the platform
    // allows it, it runs while the core thread builds the VO and its GPU
    // context instead of after.
    let cef = if backend.cef_init_precedes_mpv_window() {
        resources.services.cef = Some(initialize_cef(
            rt,
            cef,
            resources.native.get(),
            shutdown.clone(),
            settings.clone(),
            &directories,
            &opts,
        )?);
        CefStart::Started
    } else {
        CefStart::AfterWindow(cef)
    };
    let boot = wait_for_vo_window(rt, &resources.native.get().mpv, playback, backend).await?;
    match readiness
        .wait(platform, async move { shutdown.requested().await })
        .await
    {
        Ok(()) => tracing::debug!(target: "Main", "shell renderer ready"),
        Err(shell::ReadinessError::Canceled) => return Err(BootError::Canceled.into()),
        // Product policy: failure of the connect/settings UI is fatal.
        Err(error) => return Err(error.into()),
    }
    log_mpv_versions(
        &*resources
            .native
            .get()
            .mpv
            .handle()
            .map_err(BootError::from)?,
    )?;
    let overlay = OverlayStart {
        lifecycle,
        theme_color,
        router,
        shell: shell_handle,
        menu,
        settings,
        directories,
    };
    run_with_cef(rt, boot, cef, overlay, resources, &opts, instance).await
}

// =====================================================================
// mpv boot helpers + VO wait loop
// =====================================================================

fn mpv_log_level_from_filter() -> &'static str {
    let e = |level| jfn_logging::log_enabled(Category::Mpv, level);
    if e(Level::Trace) {
        "debug"
    } else if e(Level::Debug) {
        "v"
    } else if e(Level::Info) {
        "info"
    } else if e(Level::Warn) {
        "warn"
    } else if e(Level::Error) {
        "error"
    } else {
        "no"
    }
}

/// What one drained libmpv event means for the boot wait.
enum BootEvent {
    /// The queue was empty, or the parked wait timed out.
    Idle,
    /// Folded into boot state.
    Consumed,
}

/// Produces startup evidence from the current window and captured background.
fn boot_progress(
    backend: &'static dyn Platform,
    boot: &BackgroundCapture,
) -> Result<Option<ReadyBoot>, BootError> {
    let BackgroundCapture::Applied { user_video_bg } = boot else {
        return Ok(None);
    };
    match backend.window_owner().source().window_state() {
        Ok(_) => {}
        Err(WindowStateError::NoWindow | WindowStateError::WebOffsetUnstated) => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    if !backend.mpv_host().host_ready() {
        return Ok(None);
    }
    Ok(Some(ReadyBoot {
        user_video_bg: *user_video_bg,
    }))
}

// =====================================================================
// run_with_cef body — Rust port
// =====================================================================

fn cef_severity_for_cef_filter() -> jfn_cef::LogSeverity {
    let enabled = |level| jfn_logging::log_enabled(Category::Cef, level);
    if enabled(Level::Trace) || enabled(Level::Debug) {
        jfn_cef::LogSeverity::Verbose
    } else if enabled(Level::Info) {
        jfn_cef::LogSeverity::Info
    } else if enabled(Level::Warn) {
        jfn_cef::LogSeverity::Warning
    } else {
        jfn_cef::LogSeverity::Error
    }
}

struct OverlayStart {
    lifecycle: UnboundedReceiver<LifecycleEvent>,
    theme_color: ThemeColor,
    router: Arc<jfn_input::Router>,
    shell: ShellHandle,
    menu: AppMenu,
    settings: CurrentSettings,
    directories: Directories,
}

/// Owns the `run_with_cef` body — invoked once by `jfn_app_main`.
async fn run_with_cef(
    rt: &tokio::runtime::Handle,
    boot: ReadyBoot,
    cef: CefStart,
    start: OverlayStart,
    resources: &mut StartupResources<InitializedNative>,
    opts: &StartupOptions,
    instance: &Instance,
) -> Result<c_int, StartupError> {
    let StartupResources { services, native } = &mut *resources;
    let native = native.get();
    let InitializedNative {
        backend,
        platform,
        mpv,
        gpu,
    } = native;
    let decorations = start.settings.read(Settings::configured_window_decorations);
    if backend.resolve_window_decorations(decorations) == WindowDecorations::ServerThemed {
        backend
            .follow_theme_color(rt, start.theme_color.subscribe())
            .map_err(StartupError::ThemeColor)?;
    }
    let device_profile_json = device_profile(mpv, &start.settings)?;
    if let CefStart::AfterWindow(runtime) = cef {
        services.cef = Some(initialize_cef(
            rt,
            runtime,
            native,
            services.shutdown.clone(),
            start.settings.clone(),
            &start.directories,
            opts,
        )?);
    }
    let playback = services
        .playback
        .as_mut()
        .ok_or(StartupError::PlaybackMissing)?;
    let (hz, rate) = mpv
        .handle()
        .and_then(|mpv| boot_display_hz(&mpv, &playback.handle(), gpu.refresh()))
        .map_err(StartupError::DisplayRefreshRate)?;
    boot_mpv_reconcile(
        *backend,
        &*mpv.handle().map_err(MpvReconcileError::from)?,
        hz,
        &start.settings,
    )?;
    playback
        .connect(rt)
        .map_err(StartupError::PlaybackCoordinator)?;
    playback.handle().reconcile_window_mode()?;
    let mpv_theme_color = start.theme_color.subscribe();
    let (page_color, reported) = tokio::sync::watch::channel(*mpv_theme_color.borrow());
    rt.spawn(start.theme_color.publish(
        reported,
        boot.user_video_bg,
        playback.handle().chrome().subscribe(),
    ));
    let cef = services.cef.as_ref().ok_or(StartupError::CefMissing)?;
    let StartedOverlay {
        manager_task,
        overlay,
        frame_driver,
    } = start_web_overlay(
        rt,
        cef,
        platform,
        &start.shell,
        start.lifecycle,
        jfn_cef::WebOverlayConfig {
            on_event: Arc::new({
                let shell = start.shell.clone();
                move |event| shell.web_event(event)
            }),
            frame_rate: rate,
            shared_textures: cef.shared_textures,
            device_profile_json,
            application_menu: start.menu.cef_menu(),
            open_client_settings: Arc::new({
                let shell = start.shell.clone();
                move || shell.open_client_settings()
            }),
            page_color,
            playback: playback.handle(),
            settings: start.settings.clone(),
            directories: start.directories,
            display: gpu.refresh().clone(),
            input: start.router,
        },
    )
    .await?;
    let ingestion = if playback.handle().shutdown().is_requested() {
        Ok(())
    } else {
        playback.start_producers(instance, mpv, mpv_theme_color)
    };
    Ok(RunningRuntime {
        playback: playback.handle(),
        settings: start.settings,
        resources,
        manager_task,
        _overlay: overlay,
    }
    .run(frame_driver, ingestion)
    .await)
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    #[test]
    fn fatal_boot_event_is_failure_and_only_requested_cancellation_succeeds() -> std::io::Result<()>
    {
        let (lifecycle, _events) = tokio::sync::mpsc::unbounded_channel();
        let shutdown = Shutdown::new().0;
        let playback = PlaybackCoordinator::new(
            LivePlatform::preparing(),
            Lifecycle::new(lifecycle, shutdown.clone()),
            shutdown,
            WindowChanges::default(),
        );
        let mut pump = BootPump {
            mpv: Arc::new(jfn_mpv::Handle::create().unwrap()),
            backend: Box::leak(Box::new(crate::fake_platform::FakePlatform::default())),
            boot: BackgroundCapture::Pending,
            playback: playback.handle(),
            outcome: Err(BootError::Canceled),
        };
        let rt = tokio::runtime::Builder::new_current_thread().build()?;
        assert!(matches!(
            rt.block_on(pump.consume(jfn_mpv::api::WaitEvent::Event(jfn_mpv::Event::Shutdown))),
            Err(BootError::MpvTerminated)
        ));
        assert_eq!(BootError::MpvTerminated.exit_code(), EXIT_FAILURE);
        assert_eq!(BootError::Canceled.exit_code(), EXIT_SUCCESS);
        Ok(())
    }
    #[test]
    fn native_owner_cleanup_runs_exactly_once_after_explicit_teardown() -> std::io::Result<()> {
        struct Fake(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl NativePhase for Fake {
            fn cleanup(self) -> impl Future<Output = Result<(), CleanupErrors>> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                std::future::ready(Ok(()))
            }
        }
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut owner = NativeOwner {
            phase: Some(Fake(calls.clone())),
            shutdown: Shutdown::new().0,
        };
        let rt = tokio::runtime::Builder::new_current_thread().build()?;
        assert!(rt.block_on(owner.cleanup()).is_ok());
        assert!(rt.block_on(owner.cleanup()).is_ok());
        drop(owner);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        Ok(())
    }
    #[test]
    fn native_owner_rolls_back_during_unwind() -> std::io::Result<()> {
        struct Fake(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl NativePhase for Fake {
            fn cleanup(self) -> impl Future<Output = Result<(), CleanupErrors>> {
                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
                std::future::ready(Ok(()))
            }
        }
        let injected = || {
            std::future::poll_fn(|_| -> std::task::Poll<()> {
                std::panic::resume_unwind(Box::new("injected startup panic"))
            })
        };
        let cleaned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let captured = cleaned.clone();
        let rt = tokio::runtime::Builder::new_current_thread().build()?;
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                rt.block_on(async {
                    let mut owner = StartupResources {
                        services: Services::spent(Shutdown::new().0),
                        native: NativeOwner {
                            phase: Some(Fake(captured)),
                            shutdown: Shutdown::new().0,
                        },
                    };
                    let outcome = caught(injected()).await;
                    owner.leave(outcome).await
                })
            }))
            .is_err()
        );
        assert!(cleaned.load(std::sync::atomic::Ordering::Relaxed));
        Ok(())
    }
}
