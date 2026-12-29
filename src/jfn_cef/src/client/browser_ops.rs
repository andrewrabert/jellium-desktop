use cef::{
    Browser, BrowserHost, BrowserSettings, CefString, Frame, ImplBrowser, ImplBrowserHost,
    ImplFrame, PaintElementType, ProcessId, WindowInfo, browser_host_create_browser,
    process_message_create, sys,
};
use std::sync::Arc;

use super::Inner;
use crate::cef_bool::{CefBool, Refused};
use crate::ipc::PageArg;
use jfn_platform_abi::PlatformError;

/// The ARGB color whose zero alpha turns on CEF's transparent painting.
const TRANSPARENT: sys::cef_color_t = 0;

#[derive(Debug, thiserror::Error)]
pub enum BrowserRefused {
    #[error("CEF refused to create the browser")]
    Native,
    #[error(transparent)]
    ExtraInfo(#[from] crate::injection::ExtraInfoError),
    #[error(transparent)]
    Settings(#[from] jfn_config::SettingsError),
}

impl Inner {
    pub(super) fn browser_clone(&self) -> Option<Browser> {
        self.browser.lock().browser.clone()
    }

    pub(super) fn host(&self) -> Option<BrowserHost> {
        self.browser_clone().and_then(|b| b.host())
    }

    pub(crate) fn close_browser_force(&self) {
        if let Some(host) = self.host() {
            host.close_browser(CefBool::True.into());
        }
    }

    pub(super) fn focused_or_main(&self) -> Option<Frame> {
        let b = self.browser_clone()?;
        b.focused_frame().or_else(|| b.main_frame())
    }

    pub(super) fn notify_screen_info_changed(&self) {
        if let Some(h) = self.host() {
            h.notify_screen_info_changed();
        }
    }

    pub(super) fn cef_was_resized(&self) {
        if let Some(h) = self.host() {
            h.was_resized();
        }
    }

    pub(crate) fn invalidate_view(&self) {
        if let Some(h) = self.host() {
            h.invalidate(PaintElementType::VIEW);
        }
    }

    /// Dead on platforms whose `CefHost` doesn't enable external
    /// `BeginFrame` — callers gate on it.
    pub(crate) fn send_external_begin_frame(&self) {
        if let Some(h) = self.host() {
            h.send_external_begin_frame();
        }
    }

    pub(super) fn cef_set_windowless_frame_rate(&self, hz: i32) {
        if let Some(h) = self.host() {
            h.set_windowless_frame_rate(hz);
        }
    }

    pub(crate) fn cef_was_hidden(&self, hidden: bool) {
        if let Some(h) = self.host() {
            h.was_hidden(CefBool::from(hidden).into());
        }
    }

    /// Tells the page the server address as it is now.
    pub(crate) fn tell_server_address(&self) {
        let address = self
            .settings
            .read(|settings| settings.server_url().to_owned());
        self.call_page("_nativeServerAddressChanged", &[PageArg::Text(&address)]);
    }

    pub(crate) fn call_page(&self, function: &str, arguments: &[PageArg<'_>]) {
        let Some(frame) = self.browser_clone().and_then(|b| b.main_frame()) else {
            return;
        };
        let Some(mut message) = crate::ipc::page_call_message(function, arguments) else {
            self.surface().platform().failed(PlatformError::new(
                "renderer message",
                format!("CEF could not create the call of {function}"),
            ));
            return;
        };
        frame.send_process_message(
            ProcessId::from(sys::cef_process_id_t::PID_RENDERER),
            Some(&mut message),
        );
    }

    pub(super) fn send_process_message_named(&self, name: &str) {
        let Some(f) = self.focused_or_main() else {
            return;
        };
        let Some(mut msg) = process_message_create(Some(&CefString::from(name))) else {
            self.surface().platform().failed(PlatformError::new(
                "renderer message",
                format!("CEF could not create {name}"),
            ));
            return;
        };
        f.send_process_message(
            ProcessId::from(sys::cef_process_id_t::PID_RENDERER),
            Some(&mut msg),
        );
    }

    pub(super) fn cef_create_browser(self: &Arc<Self>, url: &str) -> Result<(), BrowserRefused> {
        let shared = self.paint_mode.shared_textures();
        let parent: sys::cef_window_handle_t = unsafe { std::mem::zeroed() };
        let mut wi = WindowInfo::default().set_as_windowless(parent);
        wi.shared_texture_enabled = CefBool::from(shared).into();
        let external_bf = self
            .surface()
            .platform()
            .cef_host()
            .is_some_and(jfn_platform_abi::CefHost::external_begin_frame);
        wi.external_begin_frame_enabled = CefBool::from(external_bf).into();

        let mut bs = BrowserSettings {
            background_color: TRANSPARENT,
            ..BrowserSettings::default()
        };
        let frame_rate = *self.frame_rate.lock();
        if let Some(frame_rate) = frame_rate {
            bs.windowless_frame_rate = frame_rate.get();
        }
        jfn_logging::log(
            jfn_logging::Category::Cef,
            jfn_logging::Level::Debug,
            &format!(
                "create browser windowless_frame_rate={} shared_textures={shared}",
                bs.windowless_frame_rate
            ),
        );

        let extra = self.settings.read(|settings| {
            crate::injection::build_web(
                self.surface().platform().platform(),
                &self.device_profile_json,
                shared,
                settings,
            )
        })?;
        let mut extra = extra.into_dictionary()?;

        let mut client = crate::client_impl::make_client(Arc::clone(self));
        let url_cef = CefString::from(url);
        let created = browser_host_create_browser(
            Some(&wi),
            Some(&mut client),
            Some(&url_cef),
            Some(&bs),
            Some(&mut extra),
            None,
        );
        CefBool::from(created)
            .accepted()
            .map_err(|Refused| BrowserRefused::Native)
    }

    pub(super) fn exec_js_focused(&self, js: &str) {
        let Some(f) = self.focused_or_main() else {
            return;
        };
        let code = CefString::from(js);
        let url_uf = f.url();
        let url = CefString::from(&url_uf);
        f.execute_java_script(Some(&code), Some(&url), 0);
    }

    pub(crate) fn frame_paste(&self) {
        if let Some(f) = self.focused_or_main() {
            f.paste();
        }
    }

    pub(crate) fn frame_undo(&self) {
        if let Some(f) = self.focused_or_main() {
            f.undo();
        }
    }

    pub(crate) fn frame_redo(&self) {
        if let Some(f) = self.focused_or_main() {
            f.redo();
        }
    }

    pub(crate) fn frame_cut(&self) {
        if let Some(f) = self.focused_or_main() {
            f.cut();
        }
    }

    pub(crate) fn frame_copy(&self) {
        if let Some(f) = self.focused_or_main() {
            f.copy();
        }
    }

    pub(crate) fn frame_select_all(&self) {
        if let Some(f) = self.focused_or_main() {
            f.select_all();
        }
    }

    pub(crate) fn browser_alive(&self) -> bool {
        self.browser.lock().browser.is_some()
    }
}
