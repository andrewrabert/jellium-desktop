//! CEF process bootstrap.

use crate::cef_object::CefObject;
#[cfg(not(windows))]
use cef::MainArgs;
use cef::{CefString, Settings, api_hash, args, execute_process, initialize, sys};
#[cfg(not(windows))]
use std::ffi::CString;
use std::os::raw::c_int;
use std::path::PathBuf;
use std::sync::Arc;

use jfn_config::CurrentSettings;
use jfn_paths::Directories;
use jfn_platform_abi::DisplayBackend;
use jfn_playback::Shutdown;

use crate::app::{HostProcess, JfnApp, JfnAppBuilder};
use crate::cef_bool::CefBool;
use crate::runtime::{BrowserCef, LoadError, LoadedCef, ProcessDispatch, Session};
use crate::state::PendingSwitch;

// jfn constructs Chromium's `MainArgs` itself. Two entry points:
//
// * Browser process (`jfn_cef_initialize`): `MainArgs` is `[argv[0]]` —
//   see `browser_main_args`. Chromium's `base::CommandLine` parses only
//   the program name; no jfn CLI flag is ever in there.
// * Subprocess (`jfn_cef_start`): Chromium spawned this binary with an
//   argv it authored itself (`--type=renderer …` etc.). That argv is
//   forwarded to `execute_process` so CEF can dispatch on `--type=`.
//
// Initialization hands the App the switches its callbacks add.
// Chromium switch names are mapped explicitly, never passed through from CLI.
//
// CEF refcounts the App; constructing a fresh one in each FFI call is
// safe because the underlying object outlives the local once CEF has
// captured its reference.

/// What `CefExecuteProcess` answers in the browser process.
const IS_BROWSER_PROCESS: c_int = -1;

/// Runs a CEF subprocess to its end, or returns at once in the browser process.
pub fn jfn_cef_start(loaded: LoadedCef) -> Result<ProcessDispatch, LoadError> {
    if api_hash(sys::CEF_API_VERSION_LAST, 0).is_null() {
        return Err(LoadError::ApiVersion(sys::CEF_API_VERSION_LAST));
    }
    let args = args::Args::new();
    let mut app = cef::App::new(JfnAppBuilder {
        inner: JfnApp::new(HostProcess::Subprocess {
            // Chromium authored the command line, and it names no directories.
            directories: Directories::new(None, None),
        }),
        cef: CefObject::default(),
    });
    let executed = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    Ok(match executed {
        IS_BROWSER_PROCESS => ProcessDispatch::Browser(BrowserCef { loaded }),
        exit_code => ProcessDispatch::SubprocessExit(exit_code),
    })
}

fn platform_switches(backend: DisplayBackend) -> Vec<PendingSwitch> {
    match backend {
        DisplayBackend::Wayland => vec![
            PendingSwitch::with_value("ozone-platform", "wayland"),
            // OSR honors GetScreenInfo device_scale_factor only without the
            // fractional-scale protocol.
            PendingSwitch::with_value("disable-features", "WaylandFractionalScaleV1"),
        ],
        DisplayBackend::X11 => vec![PendingSwitch::with_value("ozone-platform", "x11")],
        DisplayBackend::MacOS => vec![
            PendingSwitch::flag("single-process"),
            PendingSwitch::flag("use-mock-keychain"),
            PendingSwitch::with_value("password-store", "basic"),
        ],
        DisplayBackend::Windows => vec![PendingSwitch::with_value("use-angle", "d3d11")],
    }
}

/// Builds `CefSettings` and calls `CefInitialize` once for the browser owner.
pub fn jfn_cef_initialize(
    _runtime: &crate::LoadedCef,
    runtime: &jfn_platform_abi::PlatformRuntime,
    gpu: &jfn_gpu_paint::Surfaces,
    session: &Arc<Session>,
    shutdown: Shutdown,
    settings: CurrentSettings,
    options: &crate::InitOptions,
) -> Result<(), crate::InitError> {
    let platform = runtime.platform();
    let paths = platform.cef_paths()?;
    let mut pending_switches = platform_switches(platform.display());
    // Only Windows names the device's adapter to Chromium.
    #[cfg(not(windows))]
    let _ = gpu;
    #[cfg(windows)]
    {
        let luid = jfn_gpu_paint::adapter_luid(gpu.adapter())?;
        pending_switches.push(PendingSwitch::with_value(
            "use-adapter-luid",
            &format!("{},{}", luid >> 32, luid as u32),
        ));
    }
    if options.disable_gpu_compositing {
        pending_switches.push(PendingSwitch::flag("disable-gpu-compositing"));
    }

    let cef_path = |path: PathBuf| {
        path.to_str()
            .map(CefString::from)
            .ok_or_else(|| crate::InitError::PathNotUnicode(path.clone()))
    };
    let mut cef_settings = Settings {
        no_sandbox: CefBool::True.into(),
        windowless_rendering_enabled: CefBool::True.into(),
        disable_signal_handlers: CefBool::True.into(),
        log_severity: options.log_severity.native(),
        remote_debugging_port: options.remote_debugging_port.native(),
        locale: CefString::from("en-US"),
        user_agent: CefString::from(concat!(
            "Mozilla/5.0 jellium-desktop/",
            env!("JFN_APP_VERSION")
        )),
        root_cache_path: cef_path(options.root_cache_path.clone())?,
        ..Settings::default()
    };
    let cef_host = platform.cef_host();
    cef_settings.external_message_pump = CefBool::from(cef_host.is_some()).into();
    cef_settings.multi_threaded_message_loop = CefBool::from(cef_host.is_none()).into();

    if let Some(path) = paths.browser_subprocess_path {
        cef_settings.browser_subprocess_path = cef_path(path)?;
    }
    if let Some(path) = paths.framework_dir_path {
        cef_settings.framework_dir_path = cef_path(path)?;
    }
    if let Some(path) = paths.resources_dir_path {
        cef_settings.resources_dir_path = cef_path(path)?;
    }
    if let Some(path) = paths.locales_dir_path {
        cef_settings.locales_dir_path = cef_path(path)?;
    }

    let full_argv = platform.display().cef_full_browser_argv();
    let main_args = if full_argv {
        args::Args::new().as_main_args().clone()
    } else {
        // Windows `MainArgs` carries an HINSTANCE, not argv, and always
        // takes the `full_argv` path above — `browser_main_args` is
        // unbuildable there.
        #[cfg(not(windows))]
        {
            browser_main_args()?
        }
        #[cfg(windows)]
        {
            args::Args::new().as_main_args().clone()
        }
    };

    // chrome/browser/chrome_browser_main_posix.cc installs SIGINT/SIGTERM
    // handlers during CefInitialize and that path is not gated by
    // disable_signal_handlers. Snapshot the caller's handlers and restore
    // afterward so Chromium's installs are confined to the init window.
    let signals = jfn_platform_abi::SignalGuard::new().map_err(crate::InitError::SignalHandlers)?;

    // An external pump must install its run-loop hooks before
    // CefInitialize so the first OnScheduleMessagePumpWork (fired
    // synchronously during init) finds them ready.
    if let Some(host) = cef_host {
        host.pump_init().map_err(crate::InitError::Pump)?;
    }

    let mut app = cef::App::new(JfnAppBuilder {
        inner: JfnApp::new(HostProcess::Browser {
            platform: runtime.live().clone(),
            shutdown,
            switches: pending_switches,
            settings,
        }),
        cef: CefObject::default(),
    });
    let initialized = CefBool::from(initialize(
        Some(&main_args),
        Some(&cef_settings),
        Some(&mut app),
        std::ptr::null_mut(),
    ));
    let started = match (initialized, signals.restore()) {
        (CefBool::True, restored) => restored
            .map_err(crate::InitError::SignalHandlers)
            .and_then(|()| Ok(crate::ready::post_cef_ready(session)?)),
        (CefBool::False, Ok(())) => Err(crate::InitError::Native),
        (CefBool::False, Err(e)) => Err(crate::InitError::NativeAndSignalHandlers(e)),
    };
    if started.is_err() {
        if let Some(host) = cef_host {
            host.pump_shutdown();
        }
        crate::ready::stop(session);
        if initialized == CefBool::True {
            cef::shutdown();
        }
    }
    started
}

// Construct Chromium's browser-process `MainArgs` as `[argv[0]]`. The
// program name and the pointer to it are leaked because CEF retains the raw
// pointers past the `initialize()` call (and across the lifetime of the run
// loop on some code paths).
#[cfg(not(windows))]
fn browser_main_args() -> Result<MainArgs, crate::InitError> {
    let program = std::env::args_os()
        .next()
        .ok_or(crate::InitError::NoProgramName)?;
    let program = CString::new(program.into_encoded_bytes())?;
    Ok(MainArgs {
        argc: 1,
        argv: Box::leak(Box::new(program.into_raw())),
    })
}

pub fn jfn_cef_shutdown(runtime: &crate::InitializedCef) {
    // Gate further external-pump dispatches before tearing down CEF state.
    if let Some(host) = runtime.platform().cef_host() {
        host.pump_shutdown();
    }
    cef::shutdown();
}
