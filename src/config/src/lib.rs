use jfn_platform_abi::{
    LogicalSize, PhysicalSize, ScreenName, WindowDecorations, WindowPlacement, WindowPos,
};
use parking_lot::Mutex;
use serde::{Deserialize, Deserializer, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread::JoinHandle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

mod hardware_decode;
pub use hardware_decode::{Hwdec, UnknownHwdec, hwdec_options};

const DEVICE_NAME_MAX: usize = 64;

#[derive(Clone, Debug, Default)]
pub struct JfnWindowGeometry {
    pub logical: Option<LogicalSize>,
    pub physical: Option<PhysicalSize>,
    pub placement: Option<WindowPlacement>,
    pub maximized: bool,
}

#[derive(Clone, Debug, Default)]
struct SettingsData {
    server_url: String,
    hwdec: Hwdec,
    audio_passthrough: String,
    audio_channels: String,
    log_level: String,
    device_name: String,
    window: JfnWindowGeometry,
    chrome: Chrome,
    audio_exclusive: bool,
    disable_gpu_compositing: bool,
    force_transcoding: bool,
}

/// How the window's frame and the page's scrollbar are drawn.
#[derive(Clone, Debug)]
struct Chrome {
    transparent_titlebar: bool,
    decorations: Option<WindowDecorations>,
    hide_scrollbar: bool,
}

impl Default for Chrome {
    fn default() -> Self {
        Self {
            transparent_titlebar: true,
            decorations: None,
            hide_scrollbar: true,
        }
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
struct SettingsFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    server_url: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    window_width: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    window_height: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    window_logical_width: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    window_logical_height: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    window_x: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    window_y: Option<i32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    window_screen: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    window_maximized: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    hwdec: Option<Hwdec>,

    #[serde(skip_serializing_if = "Option::is_none")]
    audio_passthrough: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    audio_exclusive: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    audio_channels: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    disable_gpu_compositing: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    transparent_titlebar: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    log_level: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    force_transcoding: Option<bool>,

    #[serde(
        deserialize_with = "window_decorations",
        skip_serializing_if = "Option::is_none"
    )]
    window_decorations: Option<WindowDecorations>,

    #[serde(skip_serializing_if = "Option::is_none")]
    hide_scrollbar: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    device_name: Option<String>,
}

fn window_decorations<'de, D>(deserializer: D) -> Result<Option<WindowDecorations>, D::Error>
where
    D: Deserializer<'de>,
{
    let name = Option::<String>::deserialize(deserializer)?;
    name.map(|name| {
        WindowDecorations::parse(&name).ok_or_else(|| {
            serde::de::Error::unknown_variant(&name, &["csd", "server", "serverThemed"])
        })
    })
    .transpose()
}

/// The settings blob the web UI parses. `windowDecorations` is absent:
/// resolving its effective value needs the Platform default, unavailable in
/// the CEF renderer where this is built.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliSettings<'a> {
    hwdec: Hwdec,

    #[serde(skip_serializing_if = "Option::is_none")]
    audio_passthrough: Option<&'a str>,

    #[serde(skip_serializing_if = "Option::is_none")]
    audio_exclusive: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    audio_channels: Option<&'a str>,

    #[serde(skip_serializing_if = "Option::is_none")]
    disable_gpu_compositing: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    transparent_titlebar: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    log_level: Option<&'a str>,

    force_transcoding: bool,

    hide_scrollbar: bool,

    #[serde(skip_serializing_if = "Option::is_none")]
    device_name: Option<&'a str>,

    device_name_default: String,

    hwdec_options: &'static [&'static str],
}

impl SettingsData {
    fn overlay(&mut self, file: SettingsFile) -> Result<(), UnusableGeometry> {
        if let Some(v) = file.server_url {
            self.server_url = v;
        }
        if let Some(v) = file.hwdec {
            self.hwdec = v;
        }
        if let Some(v) = file.audio_passthrough {
            self.audio_passthrough = v;
        }
        if let Some(v) = file.audio_channels {
            self.audio_channels = v;
        }
        if let Some(v) = file.log_level {
            self.log_level = v;
        }
        if let Some(mut v) = file.device_name {
            truncate_device_name(&mut v);
            self.device_name = v;
        }
        match (file.window_width, file.window_height) {
            (None, None) => {}
            (Some(w), Some(h)) if w > 0 && h > 0 => {
                self.window.physical = Some(PhysicalSize { w, h });
            }
            _ => return Err(UnusableGeometry::PhysicalSize),
        }
        match (file.window_logical_width, file.window_logical_height) {
            (None, None) => {}
            (Some(w), Some(h)) if w > 0 && h > 0 => {
                self.window.logical = Some(LogicalSize { w, h });
            }
            _ => return Err(UnusableGeometry::LogicalSize),
        }
        let screen = file
            .window_screen
            .map(|name| ScreenName::new(name).ok_or(UnusableGeometry::Screen))
            .transpose()?;
        match (file.window_x, file.window_y) {
            (None, None) if screen.is_some() => return Err(UnusableGeometry::Screen),
            (None, None) => {}
            (Some(x), Some(y)) => {
                self.window.placement = Some(WindowPlacement::new(screen, WindowPos { x, y }));
            }
            (Some(_), None) | (None, Some(_)) => return Err(UnusableGeometry::Position),
        }
        if let Some(v) = file.window_maximized {
            self.window.maximized = v;
        }
        if let Some(v) = file.audio_exclusive {
            self.audio_exclusive = v;
        }
        if let Some(v) = file.disable_gpu_compositing {
            self.disable_gpu_compositing = v;
        }
        if let Some(v) = file.transparent_titlebar {
            self.chrome.transparent_titlebar = v;
        }
        if let Some(v) = file.force_transcoding {
            self.force_transcoding = v;
        }
        if let Some(v) = file.window_decorations {
            self.chrome.decorations = Some(v);
        }
        if let Some(v) = file.hide_scrollbar {
            self.chrome.hide_scrollbar = v;
        }
        Ok(())
    }

    fn to_file(&self) -> SettingsFile {
        SettingsFile {
            server_url: Some(self.server_url.clone()),
            window_width: self.window.physical.map(|s| s.w),
            window_height: self.window.physical.map(|s| s.h),
            window_logical_width: self.window.logical.map(|s| s.w),
            window_logical_height: self.window.logical.map(|s| s.h),
            window_x: self.window.placement.as_ref().map(|p| p.position().x),
            window_y: self.window.placement.as_ref().map(|p| p.position().y),
            window_screen: self
                .window
                .placement
                .as_ref()
                .and_then(WindowPlacement::screen)
                .map(|s| s.as_str().to_owned()),
            window_maximized: Some(self.window.maximized),
            hwdec: (self.hwdec != Hwdec::default()).then_some(self.hwdec),
            audio_passthrough: (!self.audio_passthrough.is_empty())
                .then(|| self.audio_passthrough.clone()),
            audio_exclusive: self.audio_exclusive.then_some(true),
            audio_channels: (!self.audio_channels.is_empty()).then(|| self.audio_channels.clone()),
            disable_gpu_compositing: self.disable_gpu_compositing.then_some(true),
            transparent_titlebar: (!self.chrome.transparent_titlebar).then_some(false),
            log_level: (!self.log_level.is_empty()).then(|| self.log_level.clone()),
            force_transcoding: self.force_transcoding.then_some(true),
            window_decorations: self.chrome.decorations,
            hide_scrollbar: (!self.chrome.hide_scrollbar).then_some(false),
            device_name: (!self.device_name.is_empty()).then(|| self.device_name.clone()),
        }
    }

    fn cli_json(&self) -> Result<String, SettingsError> {
        let view = CliSettings {
            hwdec: self.hwdec,
            audio_passthrough: (!self.audio_passthrough.is_empty())
                .then_some(self.audio_passthrough.as_str()),
            audio_exclusive: self.audio_exclusive.then_some(true),
            audio_channels: (!self.audio_channels.is_empty())
                .then_some(self.audio_channels.as_str()),
            disable_gpu_compositing: self.disable_gpu_compositing.then_some(true),
            transparent_titlebar: (!self.chrome.transparent_titlebar).then_some(false),
            log_level: (!self.log_level.is_empty()).then_some(self.log_level.as_str()),
            force_transcoding: self.force_transcoding,
            hide_scrollbar: self.chrome.hide_scrollbar,
            device_name: (!self.device_name.is_empty()).then_some(self.device_name.as_str()),
            device_name_default: default_device_name()?,
            hwdec_options: hwdec_options(),
        };
        serde_json::to_string(&view).map_err(SettingsError::Encode)
    }
}

struct State {
    data: SettingsData,
    path: PathBuf,
}

fn state() -> &'static Mutex<State> {
    STATE.get_or_init(|| {
        Mutex::new(State {
            data: SettingsData::default(),
            path: PathBuf::new(),
        })
    })
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();
static SAVE_LOCK: Mutex<()> = Mutex::new(());

/// The settings as they were when a save was requested, and the file they go to.
struct Snapshot {
    data: SettingsData,
    path: PathBuf,
}

enum SaveRequest {
    Save(Box<Snapshot>),
    Stop,
}

/// Writes the settings to disk on a thread of its own. Saves requested while a
/// write runs are written as one, the newest.
pub struct SettingsWriter {
    requests: SaveRequests,
    worker: JoinHandle<Result<(), SettingsError>>,
}

/// Asks the [`SettingsWriter`] it came from for saves.
#[derive(Clone)]
pub struct SaveRequests(UnboundedSender<SaveRequest>);

impl SettingsWriter {
    /// `on_failure` runs on the writer's thread when a failed save ends it;
    /// [`SettingsWriter::stop`] returns that failure.
    ///
    /// # Errors
    /// Fails when the writer's runtime or thread cannot be created.
    pub fn start(on_failure: impl FnOnce() + Send + 'static) -> Result<Self, SettingsError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(SettingsError::WorkerRuntime)?;
        let (requests, requested) = unbounded_channel();
        let worker = std::thread::Builder::new()
            .name("settings-writer".into())
            .spawn(move || {
                let written = runtime.block_on(write_requested(requested));
                if written.is_err() {
                    on_failure();
                }
                written
            })
            .map_err(SettingsError::WorkerThread)?;
        Ok(Self {
            requests: SaveRequests(requests),
            worker,
        })
    }

    #[must_use]
    pub fn requests(&self) -> SaveRequests {
        self.requests.clone()
    }

    /// Writes the saves requested so far, then ends the writer. Later requests
    /// fail.
    ///
    /// # Errors
    /// Fails with the failed save that ended the writer, or when its thread
    /// panicked.
    pub fn stop(self) -> Result<(), SettingsError> {
        let stopping = self.requests.0.send(SaveRequest::Stop);
        self.worker
            .join()
            .map_err(|_panic| SettingsError::WorkerPanicked)??;
        stopping.map_err(|_ended| SettingsError::WorkerStopped)
    }
}

impl SaveRequests {
    /// Saves the settings as they are now.
    ///
    /// # Errors
    /// Fails once the writer has ended.
    pub fn request(&self) -> Result<(), SettingsError> {
        let snapshot = {
            let state = state().lock();
            Snapshot {
                data: state.data.clone(),
                path: state.path.clone(),
            }
        };
        self.0
            .send(SaveRequest::Save(Box::new(snapshot)))
            .map_err(|_ended| SettingsError::WorkerStopped)
    }
}

async fn write_requested(
    mut requested: UnboundedReceiver<SaveRequest>,
) -> Result<(), SettingsError> {
    let mut newest = None;
    loop {
        // Waits only with nothing left to write.
        let request = if newest.is_some() {
            requested.try_recv().ok()
        } else {
            match requested.recv().await {
                Some(request) => Some(request),
                None => return Ok(()),
            }
        };
        match request {
            Some(SaveRequest::Save(snapshot)) => newest = Some(snapshot),
            // What was requested before the close is still received.
            Some(SaveRequest::Stop) => requested.close(),
            None => {
                if let Some(snapshot) = newest.take() {
                    save_data(&snapshot.path, &snapshot.data)?;
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum UnusableGeometry {
    #[error("windowWidth and windowHeight are not one positive size")]
    PhysicalSize,
    #[error("windowLogicalWidth and windowLogicalHeight are not one positive size")]
    LogicalSize,
    #[error("windowScreen names no screen that windowX and windowY are on")]
    Screen,
    #[error("only one of windowX and windowY is saved")]
    Position,
}

#[derive(Debug, thiserror::Error)]
#[error("this machine's name: {0}")]
pub struct DeviceNameError(#[from] std::env::VarError);

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("settings read from {}: {source}", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("settings in {}: {source}", path.display())]
    Malformed {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("settings in {}: {source}", path.display())]
    Geometry {
        path: PathBuf,
        source: UnusableGeometry,
    },
    #[error(transparent)]
    DeviceName(#[from] DeviceNameError),
    #[error("settings encoding: {0}")]
    Encode(#[source] serde_json::Error),
    #[error("settings write to {}: {source}", path.display())]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("settings writer runtime: {0}")]
    WorkerRuntime(#[source] std::io::Error),
    #[error("settings writer thread: {0}")]
    WorkerThread(#[source] std::io::Error),
    #[error("the settings writer has stopped")]
    WorkerStopped,
    #[error("the settings writer panicked")]
    WorkerPanicked,
}

fn save_data(path: &Path, data: &SettingsData) -> Result<(), SettingsError> {
    let mut text = serde_json::to_string_pretty(&data.to_file()).map_err(SettingsError::Encode)?;
    text.push('\n');
    let _guard = SAVE_LOCK.lock();
    jfn_paths::write_atomic(path, text.as_bytes()).map_err(|source| SettingsError::Write {
        path: path.to_path_buf(),
        source,
    })
}

// =====================================================================
// Public Rust API
// =====================================================================

/// Initialize the settings store with the on-disk path. Idempotent: only the
/// first call sets the path; subsequent calls are ignored.
pub fn settings_init(path: &Path) {
    let mut st = state().lock();
    if st.path.as_os_str().is_empty() {
        st.path = path.to_path_buf();
    }
}

/// Load settings from the configured path. Missing keys keep their defaults, and
/// so does every key when the file does not exist yet.
///
/// # Errors
/// Fails when the file cannot be read, contains invalid JSON, or holds a key
/// whose value is not one the setting takes.
pub fn settings_load() -> Result<(), SettingsError> {
    let mut st = state().lock();
    let path = st.path.clone();
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(SettingsError::Read { path, source }),
    };
    let file = serde_json::from_str::<SettingsFile>(&contents).map_err(|source| {
        SettingsError::Malformed {
            path: path.clone(),
            source,
        }
    })?;
    st.data
        .overlay(file)
        .map_err(|source| SettingsError::Geometry { path, source })
}

/// Serialize current state and atomically write to the configured path.
///
/// # Errors
/// Fails when the settings cannot be encoded or written.
pub fn settings_save() -> Result<(), SettingsError> {
    let (path, snap) = {
        let st = state().lock();
        (st.path.clone(), st.data.clone())
    };
    save_data(&path, &snap)
}

macro_rules! string_accessors {
    ($getter:ident, $setter:ident, $field:ident) => {
        pub fn $getter() -> String {
            state().lock().data.$field.clone()
        }
        pub fn $setter(v: &str) {
            state().lock().data.$field = v.to_string();
        }
    };
}

macro_rules! bool_accessors {
    ($getter:ident, $setter:ident, $field:ident) => {
        pub fn $getter() -> bool {
            state().lock().data.$field
        }
        pub fn $setter(v: bool) {
            state().lock().data.$field = v;
        }
    };
}

string_accessors!(server_url, set_server_url, server_url);

#[must_use]
pub fn hwdec() -> Hwdec {
    state().lock().data.hwdec
}

pub fn set_hwdec(v: Hwdec) {
    state().lock().data.hwdec = v;
}
string_accessors!(audio_passthrough, set_audio_passthrough, audio_passthrough);
string_accessors!(audio_channels, set_audio_channels, audio_channels);
string_accessors!(log_level, set_log_level, log_level);

#[must_use]
pub fn device_name() -> String {
    state().lock().data.device_name.clone()
}

/// Clamp to the server's 64-byte `DeviceName` column, never splitting a
/// character.
fn truncate_device_name(s: &mut String) {
    if s.len() <= DEVICE_NAME_MAX {
        return;
    }
    let mut end = DEVICE_NAME_MAX;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

/// # Errors
/// Fails when the hostname is not Unicode.
#[cfg(unix)]
pub fn default_device_name() -> Result<String, DeviceNameError> {
    let mut s = gethostname::gethostname()
        .into_string()
        .map_err(std::env::VarError::NotUnicode)?;
    truncate_device_name(&mut s);
    Ok(s)
}

#[cfg(windows)]
pub fn default_device_name() -> Result<String, DeviceNameError> {
    let mut s = std::env::var("COMPUTERNAME")?;
    truncate_device_name(&mut s);
    Ok(s)
}

/// Setter for `device_name`.
///
/// Trims and collapses whitespace, truncates to the
/// server's 64-char `DeviceName` column limit, and clears the override when the
/// result matches `platform_default` (so hostname changes propagate
/// automatically on the next launch).
pub fn set_device_name(raw: &str, platform_default: &str) {
    let cleaned = normalize_device_name(raw, platform_default);
    state().lock().data.device_name = cleaned;
}

bool_accessors!(audio_exclusive, set_audio_exclusive, audio_exclusive);
bool_accessors!(
    disable_gpu_compositing,
    set_disable_gpu_compositing,
    disable_gpu_compositing
);
#[must_use]
pub fn transparent_titlebar() -> bool {
    state().lock().data.chrome.transparent_titlebar
}

pub fn set_transparent_titlebar(v: bool) {
    state().lock().data.chrome.transparent_titlebar = v;
}
bool_accessors!(force_transcoding, set_force_transcoding, force_transcoding);
/// The user's explicit decoration choice, unresolved; `None` when unset.
#[must_use]
pub fn configured_window_decorations() -> Option<WindowDecorations> {
    state().lock().data.chrome.decorations
}

pub fn set_window_decorations(v: Option<WindowDecorations>) {
    state().lock().data.chrome.decorations = v;
}

#[must_use]
pub fn hide_scrollbar() -> bool {
    state().lock().data.chrome.hide_scrollbar
}

pub fn set_hide_scrollbar(v: bool) {
    state().lock().data.chrome.hide_scrollbar = v;
}

#[must_use]
pub fn window_geometry() -> JfnWindowGeometry {
    state().lock().data.window.clone()
}

pub fn set_window_geometry(g: JfnWindowGeometry) {
    state().lock().data.window = g;
}

/// # Errors
/// Fails when this machine's name cannot be read or the settings cannot be
/// encoded.
pub fn cli_json() -> Result<String, SettingsError> {
    let snap = state().lock().data.clone();
    snap.cli_json()
}

fn normalize_device_name(raw: &str, platform_default: &str) -> String {
    // Server's auth header parser preserves whitespace verbatim, so " foo "
    // would round-trip into the Devices table.
    let mut trimmed = String::with_capacity(raw.len());
    let mut in_space = true;
    for c in raw.chars() {
        let ws = matches!(c, ' ' | '\t' | '\r' | '\n' | '\u{0b}' | '\u{0c}');
        if ws {
            if !in_space {
                trimmed.push(' ');
            }
            in_space = true;
        } else {
            trimmed.push(c);
            in_space = false;
        }
    }
    if trimmed.ends_with(' ') {
        trimmed.pop();
    }
    truncate_device_name(&mut trimmed);
    if trimmed == platform_default {
        trimmed.clear();
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::{
        LogicalSize, PhysicalSize, ScreenName, SettingsData, SettingsFile, UnusableGeometry,
        WindowDecorations, WindowPlacement, WindowPos, default_device_name, normalize_device_name,
    };

    const PLATFORM: &str = "platform-host";

    /// Top-level keys in the order they appear in the text; `serde_json::Value`
    /// would reorder them.
    fn keys(json: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut depth = 0usize;
        let mut chars = json.chars();
        let mut current = String::new();
        let mut in_string = false;
        while let Some(c) = chars.next() {
            if in_string {
                match c {
                    '\\' => {
                        chars.next();
                    }
                    '"' => in_string = false,
                    _ => current.push(c),
                }
                continue;
            }
            match c {
                '"' => {
                    in_string = true;
                    current.clear();
                }
                ':' if depth == 1 => out.push(std::mem::take(&mut current)),
                '{' | '[' => depth += 1,
                '}' | ']' => depth -= 1,
                _ => {}
            }
        }
        out
    }

    fn loaded(json: &str) -> SettingsData {
        let file: SettingsFile = serde_json::from_str(json).expect("valid json");
        let mut data = SettingsData::default();
        data.overlay(file).expect("usable geometry");
        data
    }

    #[test]
    fn default_settings_write_only_server_url_and_maximized() {
        let text = serde_json::to_string(&SettingsData::default().to_file()).expect("serializes");
        assert_eq!(text, r#"{"serverUrl":"","windowMaximized":false}"#);
    }

    #[test]
    fn every_key_writes_in_schema_order() {
        let data = SettingsData {
            server_url: "http://host".into(),
            hwdec: "auto".parse().expect("auto is offered everywhere"),
            audio_passthrough: "eac3".into(),
            audio_channels: "stereo".into(),
            log_level: "debug".into(),
            device_name: "box".into(),
            window: super::JfnWindowGeometry {
                logical: Some(LogicalSize { w: 5, h: 6 }),
                physical: Some(PhysicalSize { w: 3, h: 4 }),
                placement: Some(WindowPlacement::new(
                    ScreenName::new("DISPLAY2".into()),
                    WindowPos { x: 1, y: 2 },
                )),
                maximized: true,
            },
            chrome: super::Chrome {
                transparent_titlebar: false,
                decorations: Some(WindowDecorations::ServerThemed),
                hide_scrollbar: false,
            },
            audio_exclusive: true,
            disable_gpu_compositing: true,
            force_transcoding: true,
        };
        let text = serde_json::to_string(&data.to_file()).expect("serializes");
        assert_eq!(
            keys(&text),
            [
                "serverUrl",
                "windowWidth",
                "windowHeight",
                "windowLogicalWidth",
                "windowLogicalHeight",
                "windowX",
                "windowY",
                "windowScreen",
                "windowMaximized",
                "hwdec",
                "audioPassthrough",
                "audioExclusive",
                "audioChannels",
                "disableGpuCompositing",
                "transparentTitlebar",
                "logLevel",
                "forceTranscoding",
                "windowDecorations",
                "hideScrollbar",
                "deviceName",
            ]
        );
        assert!(text.contains(r#""windowDecorations":"serverThemed""#));
    }

    #[test]
    fn absent_keys_leave_defaults() {
        let data = loaded(r#"{"serverUrl":"http://host"}"#);
        assert_eq!(data.server_url, "http://host");
        assert!(data.chrome.transparent_titlebar);
        assert!(data.chrome.hide_scrollbar);
        assert_eq!(data.window.placement, None);
    }

    #[test]
    fn transparent_titlebar_false_round_trips_and_true_is_omitted() {
        let false_data = loaded(r#"{"transparentTitlebar":false}"#);
        assert!(!false_data.chrome.transparent_titlebar);
        let false_json = serde_json::to_string(&false_data.to_file()).expect("serializes");
        assert!(false_json.contains(r#""transparentTitlebar":false"#));
        assert!(!loaded(&false_json).chrome.transparent_titlebar);

        let true_json =
            serde_json::to_string(&SettingsData::default().to_file()).expect("serializes");
        assert!(!true_json.contains("transparentTitlebar"));
        assert!(loaded(&true_json).chrome.transparent_titlebar);
    }

    #[test]
    fn a_wrong_typed_key_fails_the_load() {
        for (json, reason) in [
            (
                r#"{"windowWidth":"wide","windowHeight":900,"serverUrl":"http://host"}"#,
                r#"invalid type: string "wide", expected i32"#,
            ),
            (
                r#"{"serverUrl":"http://host","hideScrollbar":7}"#,
                "invalid type: integer `7`, expected a boolean",
            ),
        ] {
            let error = serde_json::from_str::<SettingsFile>(json).expect_err(json);
            assert!(error.to_string().starts_with(reason), "{json}: {error}");
        }
    }

    #[test]
    fn window_sizes_load_only_with_both_axes_positive() {
        let data = loaded(concat!(
            r#"{"windowWidth":1600,"windowHeight":900,"#,
            r#""windowLogicalWidth":1280,"windowLogicalHeight":720}"#,
        ));
        assert_eq!(data.window.physical, Some(PhysicalSize { w: 1600, h: 900 }));
        assert_eq!(data.window.logical, Some(LogicalSize { w: 1280, h: 720 }));

        for (json, unusable) in [
            (r#"{"windowWidth":1600}"#, UnusableGeometry::PhysicalSize),
            (
                r#"{"windowLogicalWidth":1280}"#,
                UnusableGeometry::LogicalSize,
            ),
            (
                r#"{"windowWidth":0,"windowHeight":900}"#,
                UnusableGeometry::PhysicalSize,
            ),
            (
                r#"{"windowLogicalWidth":1280,"windowLogicalHeight":0}"#,
                UnusableGeometry::LogicalSize,
            ),
            (
                r#"{"windowWidth":-1600,"windowHeight":900}"#,
                UnusableGeometry::PhysicalSize,
            ),
            (
                r#"{"windowLogicalWidth":1280,"windowLogicalHeight":-720}"#,
                UnusableGeometry::LogicalSize,
            ),
        ] {
            let file: SettingsFile = serde_json::from_str(json).expect("valid json");
            let mut data = SettingsData::default();
            assert_eq!(data.overlay(file), Err(unusable), "{json}");
            assert_eq!(data.window.physical, None, "{json}");
            assert_eq!(data.window.logical, None, "{json}");
            let text = serde_json::to_string(&data.to_file()).expect("serializes");
            assert!(!text.contains("windowWidth"), "{json}");
            assert!(!text.contains("windowLogicalWidth"), "{json}");
        }
    }

    #[test]
    fn a_negative_window_position_round_trips() {
        let data = loaded(r#"{"windowX":-1920,"windowY":-40}"#);
        assert_eq!(
            data.window.placement,
            Some(WindowPlacement::new(None, WindowPos { x: -1920, y: -40 }))
        );
        let text = serde_json::to_string(&data.to_file()).expect("serializes");
        assert!(text.contains(r#""windowX":-1920,"windowY":-40"#));
        assert!(!text.contains("windowScreen"));
    }

    #[test]
    fn a_window_screen_round_trips_with_its_position() {
        let data = loaded(r#"{"windowX":100,"windowY":50,"windowScreen":"\\\\.\\DISPLAY2"}"#);
        let expected = Some(WindowPlacement::new(
            ScreenName::new(r"\\.\DISPLAY2".into()),
            WindowPos { x: 100, y: 50 },
        ));
        assert_eq!(data.window.placement, expected);
        let text = serde_json::to_string(&data.to_file()).expect("serializes");
        assert!(text.contains(r#""windowX":100,"windowY":50,"windowScreen":"\\\\.\\DISPLAY2""#));
        assert_eq!(loaded(&text).window.placement, expected);
    }

    #[test]
    fn an_absent_window_screen_names_the_primary_and_an_unnamed_one_fails_the_load() {
        let data = loaded(r#"{"windowX":100,"windowY":50}"#);
        assert_eq!(
            data.window.placement,
            Some(WindowPlacement::new(None, WindowPos { x: 100, y: 50 }))
        );
        let text = serde_json::to_string(&data.to_file()).expect("serializes");
        assert!(!text.contains("windowScreen"));

        let file: SettingsFile =
            serde_json::from_str(r#"{"windowX":100,"windowY":50,"windowScreen":""}"#)
                .expect("valid json");
        let mut data = SettingsData::default();
        assert_eq!(data.overlay(file), Err(UnusableGeometry::Screen));
        assert_eq!(data.window.placement, None);

        let error = serde_json::from_str::<SettingsFile>(
            r#"{"windowX":100,"windowY":50,"windowScreen":7}"#,
        )
        .expect_err("a screen name is a string");
        assert!(
            error
                .to_string()
                .starts_with("invalid type: integer `7`, expected a string"),
            "{error}"
        );
    }

    #[test]
    fn a_window_screen_without_a_position_fails_the_load() {
        for (json, unusable) in [
            (r#"{"windowScreen":"DISPLAY2"}"#, UnusableGeometry::Screen),
            (
                r#"{"windowX":100,"windowScreen":"DISPLAY2"}"#,
                UnusableGeometry::Position,
            ),
        ] {
            let file: SettingsFile = serde_json::from_str(json).expect("valid json");
            let mut data = SettingsData::default();
            assert_eq!(data.overlay(file), Err(unusable), "{json}");
            assert_eq!(data.window.placement, None, "{json}");
            let text = serde_json::to_string(&data.to_file()).expect("serializes");
            assert!(!text.contains("windowScreen"), "{json}");
        }
    }

    #[test]
    fn unknown_keys_are_ignored_and_unknown_decorations_fail_the_load() {
        let data = loaded(r#"{"nope":1,"serverUrl":"u"}"#);
        assert_eq!(data.chrome.decorations, None);
        assert_eq!(data.server_url, "u");

        let error = serde_json::from_str::<SettingsFile>(
            r#"{"windowDecorations":"fancy","serverUrl":"u"}"#,
        )
        .expect_err("no such decorations");
        assert!(
            error.to_string().starts_with("unknown variant `fancy`"),
            "{error}"
        );
    }

    #[test]
    fn overlong_device_name_loads_truncated_on_char_boundary() {
        let ascii = "x".repeat(100);
        let data = loaded(&format!(r#"{{"deviceName":"{ascii}"}}"#));
        assert_eq!(data.device_name, "x".repeat(64));

        let multibyte = "é".repeat(40);
        let data = loaded(&format!(r#"{{"deviceName":"{multibyte}"}}"#));
        assert!(data.device_name.len() <= 64);
        assert_eq!(data.device_name, "é".repeat(32));
    }

    #[test]
    fn cli_json_emits_the_web_ui_contract() {
        let data = SettingsData {
            chrome: super::Chrome {
                transparent_titlebar: false,
                ..super::Chrome::default()
            },
            device_name: "box".into(),
            ..SettingsData::default()
        };
        let text = data.cli_json().expect("serializes");
        assert_eq!(
            keys(&text),
            [
                "hwdec",
                "transparentTitlebar",
                "forceTranscoding",
                "hideScrollbar",
                "deviceName",
                "deviceNameDefault",
                "hwdecOptions",
            ]
        );
        let options = serde_json::to_string(super::hwdec_options()).expect("serializes");
        assert!(text.contains(&format!(r#""hwdecOptions":{options}"#)));
        assert!(text.contains(&format!(
            r#""deviceNameDefault":"{}""#,
            default_device_name().expect("the hostname is Unicode")
        )));
    }

    #[test]
    fn trims_leading_and_trailing_whitespace() {
        assert_eq!(normalize_device_name("  foo  ", PLATFORM), "foo");
        assert_eq!(normalize_device_name("\t\nfoo\r\n", PLATFORM), "foo");
    }

    #[test]
    fn collapses_internal_whitespace_runs() {
        assert_eq!(normalize_device_name("foo  bar", PLATFORM), "foo bar");
        assert_eq!(normalize_device_name("foo\t\tbar", PLATFORM), "foo bar");
        assert_eq!(
            normalize_device_name("foo \t\nbar   baz", PLATFORM),
            "foo bar baz"
        );
    }

    #[test]
    fn whitespace_only_is_empty() {
        assert_eq!(normalize_device_name("   \t\n  ", PLATFORM), "");
    }

    #[test]
    fn preserves_single_internal_spaces() {
        assert_eq!(
            normalize_device_name("Andrew's MacBook Pro", PLATFORM),
            "Andrew's MacBook Pro"
        );
    }

    #[test]
    fn clamps_to_64_chars() {
        let long_name = "x".repeat(100);
        assert_eq!(normalize_device_name(&long_name, PLATFORM), "x".repeat(64));
    }

    #[test]
    fn clamps_after_whitespace_normalization() {
        let padded = format!("  {}  ", "x".repeat(70));
        assert_eq!(normalize_device_name(&padded, PLATFORM).len(), 64);
    }

    #[test]
    fn clears_override_when_value_equals_platform_default() {
        assert_eq!(normalize_device_name(PLATFORM, PLATFORM), "");
    }

    #[test]
    fn clears_override_when_whitespace_padded_default() {
        let padded = format!("  {PLATFORM}  ");
        assert_eq!(normalize_device_name(&padded, PLATFORM), "");
    }
}
